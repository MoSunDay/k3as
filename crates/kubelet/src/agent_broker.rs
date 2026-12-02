//! Node-side per-attempt provider broker (TODO **T7.7**, decision **Q63**).
//!
//! Q63: sandboxed Agent/opencoder/tool/subagent environments receive NO
//! provider credentials; the ONLY provider path is this node/operator owned
//! broker — ONE Unix socket per attempt, revoked when the attempt ends. It
//! runs ONLY allowlisted operations against ONE loopback upstream URL (not a
//! generic proxy) and injects credentials upstream-only (never across the
//! sandbox-facing socket); audit records carry no secrets. Wire protocol
//! (one JSON object per connection, then EOF): request `{"op":…,"payload":…}`
//! -> `{"ok":true,"body":…}` or `{"ok":false,"error":"<reason>"}`.
//!
//! T7.7 D8: operation names are OpenAI-compatible paths RELATIVE to the
//! upstream base (`chat/completions`, `embeddings` — `/` is a legal path
//! separator, `.`/`..`/empty segments are not); the upstream reply is
//! de-chunked (`agent_broker_http`) and capped separately from the request;
//! the allowlist is narrowed per attempt to the Agent's effective
//! `providerOperations` (`narrow_to_policy`).
//!
//! Boundary hardening: the egress target is loopback-only by IP literal
//! (`IpAddr::is_loopback`) or the exact `localhost` name (never a `127.`
//! hostname prefix); the upstream base path and the credential value are
//! rejected on CR/LF/control characters before the HTTP request/head is
//! assembled; and the per-attempt socket filename keeps the complete
//! `<name>-<uid8>` disambiguating suffix.
//!
//! Lifecycle (Q63, `agent_broker_server`): connections are served by a
//! BOUNDED set of concurrent per-connection tasks (no unbounded spawning,
//! explicit `broker busy` backpressure and a bounded queue wait), and
//! `revoke`/`Drop` abort every in-flight and queued task — dropping its
//! credential-bearing config and upstream TCP stream — after confirming
//! termination within a bounded wait.

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use nix::libc;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UnixStream};

#[path = "agent_broker_http.rs"] // D8: upstream body de-chunking (pure)
mod http;
#[path = "agent_broker_server.rs"] // Q63: bounded accept loop + revoke lifecycle
mod server;

#[cfg(test)] // the C7 wedge cases drive the bounded entry point directly
pub(crate) use server::spawn_broker_bounded;
pub use server::{spawn_broker, BrokerHandle};

/// 1 MiB request cap (the sandbox frame and the forwarded upstream body).
const MAX_BYTES: u64 = 1024 * 1024;
/// 8 MiB upstream response cap (D8: a non-streaming chat completion with
/// tool arguments or an embeddings batch is far larger than a request; an
/// oversized reply is an explicit error, never a silent truncation).
const MAX_RESPONSE_BYTES: u64 = 8 * 1024 * 1024;
/// Upstream write+read budget (D8: a real model answering a long prompt
/// needs tens of seconds; the sandbox-side client budgets 150 s).
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(120);
/// Upstream connect budget (C7: a wedged loopback accept queue must not hold
/// a serving permit for the whole exchange budget).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// Request-body read budget per connection (C7): a runner that never
/// half-closes is closed after this instead of holding its connection task
/// (and its permit) forever. Stays short regardless of the (much longer)
/// upstream budget.
const CONN_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// Reply write budget per connection (C7: a client that never drains its
/// reply is closed after this; the drop closes the socket).
const CONN_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// Backoff after a transient accept error (C7: EMFILE/ECONNABORTED must not
/// hot-spin the loop).
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(50);
/// Fixed rejection reason for non-loopback upstreams (Q63: no arbitrary egress).
const LOOPBACK_MSG: &str =
    "upstream must be a loopback http URL (Q63: broker is not a generic proxy)";

/// Operator-owned broker configuration. `upstream_url` is the ONLY egress
/// target (loopback `http://` only); credentials never cross the socket.
#[derive(Debug, Clone)]
pub struct BrokerConfig {
    pub upstream_url: String,
    pub credential_header: String,
    pub credential_value: String,
    pub allowed_operations: Vec<String>,
}

/// Deterministic broker-side decision (pure, testable without IO).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrokerDecision {
    Allow,
    Deny(String),
}

/// Allow iff `op` is on the operator allowlist (deny reason names the op).
pub fn check_operation(cfg: &BrokerConfig, op: &str) -> BrokerDecision {
    if !cfg.allowed_operations.iter().any(|a| a == op) {
        return BrokerDecision::Deny(format!("operation not allowlisted: {op}"));
    }
    BrokerDecision::Allow
}

/// Audit record for one brokered operation; NO credential material by construction.
pub fn broker_audit(agent: &str, attempt: &str, op: &str, allowed: bool) -> Value {
    json!({ "type": "BrokerOperation", "agent": agent, "attempt": attempt, "op": op,
        "allowed": allowed })
}

/// alnum/`-`/`_`/`.` only — header-name/path-token guard (no CRLF or path
/// separators from operator config).
fn safe_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')
}
fn safe_token(s: &str) -> bool {
    !s.is_empty() && s.chars().all(safe_char)
}

/// Upstream base path guard: `base` is interpolated into the HTTP request
/// line, so only RFC 3986 path characters pass — CR/LF, every other control
/// char, whitespace, non-ASCII and the URL delimiters `?`/`#` (which would
/// change the request target) are rejected before any socket exists.
fn safe_base(path: &str) -> bool {
    path.chars().all(|c| {
        c.is_ascii_alphanumeric()
            || matches!(
                c,
                '-' | '_'
                    | '.'
                    | '~'
                    | '/'
                    | '%'
                    | ':'
                    | '@'
                    | '!'
                    | '$'
                    | '&'
                    | '\''
                    | '('
                    | ')'
                    | '*'
                    | '+'
                    | ','
                    | ';'
                    | '='
            )
    })
}

/// Credential header VALUE guard (Q63): the value is interpolated into one
/// upstream header line, so CR/LF, every other control char (incl. TAB and
/// DEL), non-ASCII and the empty value are rejected — an invalid operator
/// config fails closed and never reaches the request builder.
fn safe_credential_value(value: &str) -> bool {
    !value.is_empty() && value.chars().all(|c| c == ' ' || c.is_ascii_graphic())
}

/// Operation-name grammar (D8): `/`-separated non-empty segments of
/// [`safe_char`]s, none of them `.` or `..` — an OpenAI-compatible path
/// relative to the upstream base (`chat/completions`), never an absolute
/// path, a traversal or an empty op.
pub fn valid_operation(op: &str) -> bool {
    !op.is_empty()
        && op
            .split('/')
            .all(|seg| safe_token(seg) && !matches!(seg, "." | ".."))
}

/// Q63 defense in depth: the per-attempt allowlist is the operator list
/// INTERSECTED with the Agent's effective `providerOperations`, so the
/// broker that actually performs the network call never serves an op the
/// spec narrowed away. The sandboxed runner is untrusted by definition;
/// its own gate is the deterministic early half, this is the enforcement.
pub fn narrow_to_policy(cfg: BrokerConfig, allowed: &BTreeSet<String>) -> BrokerConfig {
    let mut cfg = cfg;
    cfg.allowed_operations.retain(|op| allowed.contains(op));
    cfg
}

/// Socket filename component budget (chars == bytes: the whitelist is
/// ASCII). Linux `sun_path` holds 107 usable bytes and the component is
/// only one part of `<data_dir>/run/agent-broker/<component>.sock`, so it
/// stays bounded even for a long data dir.
const ATTEMPT_COMPONENT_MAX: usize = 57;
/// The internal attempt id is `<name<=48>-<uid8>` (Q63 `attempt_id`); the
/// complete uid tail is kept whenever an id has to be shortened.
const ATTEMPT_UID_TAIL: usize = 8;

/// Attempt-id → socket filename component (engine `convert::sanitize`
/// character rules). The full `<name>-<uid8>` internal id (<=57 chars) is
/// preserved, so two same-name Agents in different namespaces never share
/// (or unlink each other's) socket; longer ids keep the readable head plus
/// the complete 8-char disambiguating tail.
fn sanitize_attempt(attempt: &str) -> String {
    let clean: String = attempt
        .chars()
        .map(|c| if safe_char(c) { c } else { '-' })
        .collect();
    let clean = if clean.is_empty() {
        "attempt".to_string()
    } else {
        clean
    };
    shorten_attempt(&clean, ATTEMPT_COMPONENT_MAX).unwrap_or(clean)
}

/// Fit the socket component into the caller's actual `sun_path` budget.
/// A long data dir must not erase the uid tail or make bind fail after the
/// stale-socket unlink. `None` means even `head-uid8` cannot fit.
fn shorten_attempt(clean: &str, max: usize) -> Option<String> {
    let len = clean.chars().count();
    if len <= max {
        return Some(clean.to_string());
    }
    let head_len = max.checked_sub(ATTEMPT_UID_TAIL + 1)?;
    if head_len == 0 {
        return None;
    }
    let head: String = clean.chars().take(head_len).collect();
    let tail: String = clean.chars().skip(len - ATTEMPT_UID_TAIL).collect();
    Some(format!("{head}-{tail}"))
}

fn broker_socket_path(dir: &Path, attempt: &str) -> std::io::Result<PathBuf> {
    // Linux allocates 108 bytes including the trailing NUL.
    const SUN_PATH_BYTES: usize = 107;
    let overhead = dir.as_os_str().len() + 1 + ".sock".len();
    let available = SUN_PATH_BYTES.checked_sub(overhead).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "broker socket dir is too long",
        )
    })?;
    let clean = sanitize_attempt(attempt);
    let component =
        shorten_attempt(&clean, available.min(ATTEMPT_COMPONENT_MAX)).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "broker socket dir leaves no room for an attempt uid suffix",
            )
        })?;
    Ok(dir.join(format!("{component}.sock")))
}

struct Upstream {
    host: String,
    port: u16,
    base: String,
}

impl Upstream {
    /// `Host` header value: IPv6 literals must be bracketed (RFC 7230 §5.4).
    fn host_header(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        }
    }
}

/// Authority → (connectable host, port). ONLY loopback literals and the
/// `localhost` name pass; the host is stored without IPv6 brackets (the
/// `Host` header re-adds them) and IP literals are normalized.
fn parse_authority(authority: &str) -> Result<(String, u16), String> {
    let bad = || LOOPBACK_MSG.to_string();
    if authority.is_empty() {
        return Err(bad());
    }
    // Bracketed IPv6: `[::1]` / `[::1]:port` (the only legal URL form).
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, port) = match rest.split_once(']') {
            Some((h, "")) => (h, 80),
            Some((h, p)) => {
                let p = p.strip_prefix(':').ok_or_else(bad)?;
                (h, p.parse::<u16>().map_err(|_| bad())?)
            }
            None => return Err(bad()),
        };
        let ip: Ipv6Addr = host.parse().map_err(|_| bad())?;
        return if ip.is_loopback() {
            Ok((ip.to_string(), port))
        } else {
            Err(bad())
        };
    }
    // Bare IP literal (`::1` or `127.0.0.1`): the whole authority is parsed
    // first. `::1:8080` is itself an IPv6 literal (not loopback) and is
    // rejected, so bracketed stays the only unambiguous host:port spelling.
    if let Ok(ip) = authority.parse::<IpAddr>() {
        return if ip.is_loopback() {
            Ok((ip.to_string(), 80))
        } else {
            Err(bad())
        };
    }
    // IPv4 literal or `localhost`, with an optional `:port`.
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().map_err(|_| bad())?),
        None => (authority, 80),
    };
    if let Ok(ip) = host.parse::<IpAddr>() {
        return if ip.is_loopback() {
            Ok((ip.to_string(), port))
        } else {
            Err(bad())
        };
    }
    if host.eq_ignore_ascii_case("localhost") {
        return Ok(("localhost".to_string(), port));
    }
    Err(bad())
}

/// Parse/validate the single egress target: `http://<loopback>[:port][/base]`.
fn parse_upstream(url: &str) -> Result<Upstream, String> {
    let bad = || LOOPBACK_MSG.to_string();
    let rest = url.strip_prefix("http://").ok_or_else(bad)?;
    if rest.is_empty() {
        return Err(bad());
    }
    let i = rest.find('/').unwrap_or(rest.len());
    let (authority, path) = (&rest[..i], &rest[i..]);
    // The authority is an IP literal or `localhost`, never userinfo; query
    // and fragment delimiters, whitespace and control characters are
    // rejected before the path can reach the request line.
    if authority
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '@' | '?' | '#'))
    {
        return Err(bad());
    }
    if !safe_base(path) {
        return Err(bad());
    }
    let (host, port) = parse_authority(authority)?;
    let up = Upstream {
        host,
        port,
        base: path.trim_end_matches('/').to_string(),
    };
    Ok(up)
}

/// C7: should the accept loop END on this error? Fatal means the listener
/// can never accept again (closed/invalid descriptor, not a socket).
/// Transient conditions -- the connection vanished before accept
/// (ECONNABORTED), fd/memory exhaustion (EMFILE/ENFILE/ENOMEM), a firewall
/// EPERM, EPROTO, EINTR/EAGAIN -- are retried. Unknown errnos and synthetic
/// errors stay fatal (the pre-C7 behavior) so a persistent programming error
/// cannot hot-spin the loop.
fn accept_error_is_fatal(err: &std::io::Error) -> bool {
    match err.raw_os_error() {
        Some(errno) => !matches!(
            errno,
            libc::EAGAIN
                | libc::EINTR
                | libc::ECONNABORTED
                | libc::EMFILE
                | libc::ENFILE
                | libc::ENOMEM
                | libc::EPERM
                | libc::EPROTO
        ),
        None => !matches!(
            err.kind(),
            std::io::ErrorKind::Interrupted
                | std::io::ErrorKind::ConnectionAborted
                | std::io::ErrorKind::WouldBlock
                | std::io::ErrorKind::TimedOut
        ),
    }
}

/// One connection: read one request object (to EOF), decide, reply once.
/// Both halves are time-bounded (C7): connections are served by a bounded
/// concurrent `JoinSet` of per-connection tasks (one serving permit each),
/// so a runner that never half-closes (or never drains its reply) is closed
/// after `read_budget` and releases its permit instead of holding a serving
/// slot (or a queue position) forever.
async fn serve_conn(
    mut conn: UnixStream,
    cfg: &BrokerConfig,
    up: &Upstream,
    agent: &str,
    attempt: &str,
    read_budget: Duration,
) {
    let mut buf = Vec::new();
    let resp = match tokio::time::timeout(
        read_budget,
        (&mut conn).take(MAX_BYTES).read_to_end(&mut buf),
    )
    .await
    {
        // A read error (peer reset) keeps the pre-C7 shape: parse what we got.
        Ok(read) => {
            if let Err(e) = read {
                tracing::debug!(target: "init-pro", error = %e, "broker request read failed");
            }
            reply_for(&buf, cfg, up, agent, attempt).await
        }
        Err(_) => {
            tracing::warn!(target: "init-pro", agent, attempt, seconds = read_budget.as_secs(),
                "broker request read timed out (C7); closing the connection");
            json!({ "ok": false, "error": "request read timeout" })
        }
    };
    let _ = tokio::time::timeout(CONN_WRITE_TIMEOUT, async {
        conn.write_all(resp.to_string().as_bytes()).await?;
        conn.shutdown().await
    })
    .await;
}

/// Wire request `{"op":..., "payload":...}` (payload defaults to `{}`), or `None`
/// when malformed.
fn parse_request(buf: &[u8]) -> Option<(String, Value)> {
    let v = serde_json::from_slice::<Value>(buf).ok()?;
    let op = v.get("op")?.as_str()?.to_string();
    Some((op, v.get("payload").cloned().unwrap_or_else(|| json!({}))))
}

/// Decide one request and run the (single) allowlisted upstream call.
async fn reply_for(
    buf: &[u8],
    cfg: &BrokerConfig,
    up: &Upstream,
    agent: &str,
    attempt: &str,
) -> Value {
    match parse_request(buf) {
        Some((op, payload)) => match check_operation(cfg, &op) {
            BrokerDecision::Allow => {
                log_operation(agent, attempt, &op, true);
                match upstream_call(up, cfg, &op, &payload).await {
                    Ok(body) => json!({ "ok": true, "body": body }),
                    Err(e) => json!({ "ok": false, "error": e }),
                }
            }
            BrokerDecision::Deny(reason) => {
                log_operation(agent, attempt, &op, false);
                json!({ "ok": false, "error": reason })
            }
        },
        None => json!({ "ok": false, "error": "malformed request" }),
    }
}

/// Audit emission (the record itself is secret-free by construction).
fn log_operation(agent: &str, attempt: &str, op: &str, allowed: bool) {
    let rec = broker_audit(agent, attempt, op, allowed);
    if allowed {
        tracing::info!(target: "init-pro", record = %rec, "broker operation allowed");
    } else {
        tracing::warn!(target: "init-pro", record = %rec, "broker operation denied");
    }
}

/// The ONLY network the broker performs: HTTP/1.1 POST to the loopback
/// upstream (write half-closed after the POST); credentials injected here only.
async fn upstream_call(
    up: &Upstream,
    cfg: &BrokerConfig,
    op: &str,
    payload: &Value,
) -> Result<Value, String> {
    let body = payload.to_string();
    // Defense in depth at the interpolation point: even though
    // `spawn_broker` rejects an invalid config, the request builder never
    // emits a header line from an unchecked credential value.
    if !safe_credential_value(&cfg.credential_value) {
        return Err("invalid broker credential".to_string());
    }
    // `base` is "" or has no trailing '/', so "" also yields "/<op>".
    let path = format!("{}/{}", up.base, op);
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {host}:{port}\r\nContent-Type: application/json\r\nContent-Length: {len}\r\n{header}: {value}\r\nX-Init-Pro-Op: {op}\r\nConnection: close\r\n\r\n{body}",
        host = up.host_header(), port = up.port, len = body.len(), header = cfg.credential_header, value = cfg.credential_value,
    );
    // C7: bounded connect -- loopback usually fails fast, but a full backlog
    // must not hold a serving permit for the whole exchange budget.
    let mut stream = tokio::time::timeout(
        CONNECT_TIMEOUT,
        TcpStream::connect((up.host.as_str(), up.port)),
    )
    .await
    .map_err(|_| "upstream unavailable: connect timeout".to_string())?
    .map_err(|e| format!("upstream unavailable: {e}"))?;
    // `cap + 1`: `take` ends at the limit without an error, so one extra
    // byte is what distinguishes "exactly at the cap" from "over it".
    let raw = tokio::time::timeout(EXCHANGE_TIMEOUT, async {
        stream.write_all(req.as_bytes()).await?;
        stream.shutdown().await?;
        let mut buf = Vec::new();
        stream
            .take(MAX_RESPONSE_BYTES + 1)
            .read_to_end(&mut buf)
            .await?;
        Ok::<Vec<u8>, std::io::Error>(buf)
    })
    .await
    .map_err(|_| "upstream unavailable: timeout".to_string())?
    .map_err(|e| format!("upstream unavailable: {e}"))?;
    if raw.len() as u64 > MAX_RESPONSE_BYTES {
        return Err(format!(
            "upstream unavailable: response exceeds the {MAX_RESPONSE_BYTES}-byte cap"
        ));
    }
    const BAD_RESP: &str = "upstream unavailable: malformed response";
    let text = String::from_utf8_lossy(&raw);
    let (head, resp_body) = text.split_once("\r\n\r\n").ok_or(BAD_RESP.to_string())?;
    let code: u16 = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .ok_or(BAD_RESP.to_string())?;
    if !(200..300).contains(&code) {
        return Err(format!("upstream error: status {code}"));
    }
    // D8: de-chunk before interpreting (a chunked JSON body is not JSON).
    let body = http::decode_response_body(head, resp_body.as_bytes())?;
    let decoded = String::from_utf8_lossy(&body);
    let trimmed = decoded.trim();
    Ok(serde_json::from_str(trimmed).unwrap_or_else(|_| Value::String(trimmed.to_string())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// Default fake config; "http://127.0.0.1:9" is never hit on deny paths.
    fn cfg(url: &str, ops: &[&str]) -> BrokerConfig {
        BrokerConfig {
            upstream_url: url.to_string(),
            credential_header: "Authorization".to_string(),
            credential_value: "Bearer canary-SECRET".to_string(),
            allowed_operations: ops.iter().map(|s| s.to_string()).collect(),
        }
    }

    /// Spawn helper for the happy path (unwraps).
    async fn broker(cfg: BrokerConfig, dir: &Path, agent: &str, attempt: &str) -> BrokerHandle {
        spawn_broker(cfg, dir, agent, attempt).await.unwrap()
    }

    fn tmp(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("init-pro-broker-{tag}-{}", std::process::id()))
    }

    /// Fake local provider (AS3/AS5): records received headers, echoes hi.
    async fn spawn_fake_provider() -> (String, Arc<Mutex<Vec<(String, String)>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let rec = recorded.clone();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let rec = rec.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let _ = s.read_to_end(&mut buf).await; // client uses Connection: close
                    let head = String::from_utf8_lossy(&buf);
                    let head = head.split("\r\n\r\n").next().unwrap_or("");
                    {
                        let mut hdrs = rec.lock().unwrap();
                        hdrs.extend(head.lines().skip(1).filter_map(|l| {
                            let (n, v) = l.split_once(':')?;
                            Some((n.trim().to_lowercase(), v.trim().to_string()))
                        }));
                    }
                    let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 13\r\nConnection: close\r\n\r\n{\"echo\":\"hi\"}";
                    let _ = s.write_all(resp.as_bytes()).await;
                });
            }
        });
        (format!("http://127.0.0.1:{port}"), recorded)
    }

    /// One broker exchange: send `{"op":...}`, read the single JSON reply.
    async fn ask(socket: &Path, op: &str) -> Value {
        let mut s = tokio::net::UnixStream::connect(socket).await.unwrap();
        let msg = json!({ "op": op, "payload": { "m": 1 } }).to_string();
        s.write_all(msg.as_bytes()).await.unwrap();
        s.shutdown().await.unwrap();
        let mut buf = Vec::new();
        s.read_to_end(&mut buf).await.unwrap();
        serde_json::from_slice(&buf).unwrap()
    }

    #[test]
    fn check_operation_matches_allowlist() {
        let c = cfg("http://127.0.0.1:9", &["chat.completions"]);
        let allow = check_operation(&c, "chat.completions");
        assert_eq!(allow, BrokerDecision::Allow);
        let deny = check_operation(&c, "evil");
        assert!(matches!(deny, BrokerDecision::Deny(_)));
    }

    #[test]
    fn broker_audit_has_exactly_the_public_fields() {
        let a = broker_audit("ag1", "att1", "chat.completions", false);
        let mut keys: Vec<&str> = a.as_object().unwrap().keys().map(|k| k.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(keys, vec!["agent", "allowed", "attempt", "op", "type"]);
        assert!(a["type"] == "BrokerOperation" && a["allowed"] == false);
    }

    #[tokio::test]
    async fn broker_allows_denies_and_injects_upstream_credentials() {
        let (upstream, recorded) = spawn_fake_provider().await;
        let dir = tmp("e2e");
        let c = cfg(&upstream, &["chat.completions"]);
        let h = broker(c, &dir, "agent-x", "att-1").await;

        let ok = ask(&h.socket_path, "chat.completions").await;
        assert!(ok["ok"] == true && ok["body"]["echo"] == "hi", "{ok}");

        let before = recorded.lock().unwrap().len();
        let denied = ask(&h.socket_path, "evil").await;
        assert_eq!(denied["ok"], false);
        assert_eq!(denied["error"], "operation not allowlisted: evil");
        assert_eq!(recorded.lock().unwrap().len(), before); // deny never hit provider

        let rec = recorded.lock().unwrap().clone();
        let auth_ok = rec
            .iter()
            .any(|(n, v)| n == "authorization" && v == "Bearer canary-SECRET");
        assert!(auth_ok);

        h.revoke().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn revoke_removes_the_socket() {
        let dir = tmp("revoke");
        let h = broker(cfg("http://127.0.0.1:9", &[]), &dir, "a", "a b/c").await;
        assert!(h.socket_path.to_string_lossy().contains("a-b-c") && h.socket_path.exists());
        let path = h.socket_path.clone();
        h.revoke().await;
        assert!(!path.exists() && tokio::net::UnixStream::connect(&path).await.is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn non_loopback_upstream_is_rejected() {
        let bad = cfg("http://10.0.0.1:80/v1", &[]);
        let err = spawn_broker(bad, &tmp("reject"), "a", "t")
            .await
            .err()
            .unwrap();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("loopback"));
    }

    #[tokio::test]
    async fn secrets_never_cross_the_socket() {
        let dir = tmp("secrets");
        let h = broker(cfg("http://127.0.0.1:9", &[]), &dir, "agent-x", "att-2").await;
        let resp = ask(&h.socket_path, "evil").await; // deny: upstream never contacted
        let audit = broker_audit("agent-x", "att-2", "evil", false);
        let canary = "canary-SECRET";
        assert!(!resp.to_string().contains(canary) && !audit.to_string().contains(canary));
        assert!(!h.socket_path.to_string_lossy().contains(canary));
        h.revoke().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)] // C7 accept-loop wedge/timeout regression cases
#[path = "agent_broker_c7_tests.rs"]
mod c7_tests;

#[cfg(test)] // D8 operation grammar / narrowing / chunked + capped upstream cases
#[path = "agent_broker_d8_tests.rs"]
mod d8_tests;

#[cfg(test)] // loopback / request-injection / attempt-suffix boundary cases
#[path = "agent_broker_boundary_tests.rs"]
mod boundary_tests;

#[cfg(test)] // Q63 bounded concurrency + revoke/Drop cancellation cases
#[path = "agent_broker_lifecycle_tests.rs"]
mod lifecycle_tests;
