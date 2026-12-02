//! Deterministic fake Agent apiserver for the status write-back fences
//! (T7.1/Q37 + T7.7/Q63 review regressions). ONE live object with a uid
//! and a resourceVersion, the REAL strategic merge (`api::patch`, so the
//! `status/conditions` merge key is the production one) and the RV
//! precondition rule of `apiserver::do_patch` (stale RV -> `409`, zero
//! writes). A per-PATCH fault script injects the races a real server
//! cannot be timed into: a rejection, a dropped connection, a concurrent
//! status write, or a delete + re-create landing between the runner's
//! GET and its PATCH. `pub(crate)`: the loop-level cases in
//! `agents.rs` reuse it (one accept = one `Connection: close` exchange).

use std::collections::VecDeque;
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;

use crate::http::HttpJson;

/// The collection path the run loop LISTs / watches.
pub(crate) const AGENTS_PATH: &str = "/apis/init-pro.io/v1/agents";
/// The item path of the single served object.
pub(crate) fn item_path(name: &str) -> String {
    format!("/apis/init-pro.io/v1/namespaces/default/agents/{name}")
}

/// What the fake does to the NEXT PATCH before evaluating it.
#[derive(Debug, Clone)]
pub(crate) enum Inject {
    /// Answer with this HTTP status; the live object is untouched.
    Reject(u16),
    /// Close the connection without a response (transport failure).
    Close,
    /// A concurrent writer lands this strategic-merge body (same uid,
    /// RV bumps) first: the runner's stale RV then loses the CAS (409).
    WriteBefore(Value),
    /// Delete + re-create under a NEW uid (RV bumps) first.
    ReplaceBefore(Value),
    /// T7.7 no-overlap review: record the PATCH, then HOLD the response
    /// until the test releases the gate (a cancel landing while the
    /// Running write is in flight); the PATCH is then evaluated normally.
    Hold(std::sync::Arc<tokio::sync::Notify>),
}

#[derive(Debug, Default)]
pub(crate) struct Live {
    /// The served object; `None` = 404 (deleted).
    pub object: Option<Value>,
    pub rv: u64,
    /// Faults consumed by successive PATCH requests (empty = healthy).
    pub injects: VecDeque<Inject>,
    /// Item GET count (the re-reads of the fence).
    pub gets: usize,
    /// Parsed PATCH bodies in arrival order.
    pub patches: Vec<Value>,
    /// `watch=1` requests seen.
    pub watches: usize,
    /// LIST payload and the NDJSON events the watch streams before EOF.
    pub list_items: Vec<Value>,
    pub watch_lines: Vec<Value>,
}

impl Live {
    /// A bound, Pending Agent with the scheduler's `Scheduled` condition.
    pub fn agent(name: &str, uid: &str, phase: &str) -> Value {
        json!({
            "apiVersion": "init-pro.io/v1", "kind": "Agent",
            "metadata": {"name": name, "namespace": "default", "uid": uid,
                         "resourceVersion": "1"},
            "spec": {"prompt": "do it", "nodeName": "node-1"},
            "status": {"phase": phase, "conditions": [
                {"type": "Scheduled", "status": "True", "reason": "AgentScheduled"}
            ]}
        })
    }

    /// Project the current RV onto a copy (what a GET returns).
    fn projected(&self) -> Option<Value> {
        self.object.clone().map(|mut v| {
            v["metadata"]["resourceVersion"] = json!(self.rv.to_string());
            v
        })
    }

    /// `apiserver::do_patch` in miniature: RV precondition -> strategic
    /// merge -> RV bump. `Err(code)` = rejected with that status.
    fn apply(&mut self, patch: &Value) -> Result<Value, u16> {
        let Some(mut target) = self.object.clone() else {
            return Err(404);
        };
        if let Some(rv) = patch
            .pointer("/metadata/resourceVersion")
            .and_then(Value::as_str)
        {
            if !rv.is_empty() && rv != self.rv.to_string() {
                return Err(409);
            }
        }
        target["metadata"]["resourceVersion"] = json!(self.rv.to_string());
        let strategy = api::patch::PatchStrategy::kubernetes_defaults();
        api::patch::strategic_merge(&mut target, patch, &strategy).map_err(|_| 400u16)?;
        if let Some(meta) = target["metadata"].as_object_mut() {
            meta.remove("resourceVersion"); // wire-only (Q10), like the server
        }
        self.rv += 1;
        self.object = Some(target);
        Ok(self.projected().expect("just stored"))
    }
}

pub(crate) struct FakeAgentApi {
    client: HttpJson,
    state: Arc<Mutex<Live>>,
    _acceptor: tokio::task::JoinHandle<()>,
}

impl FakeAgentApi {
    /// The client pointing at this apiserver (`HttpJson` opens a fresh
    /// connection per request, so each accept is exactly one request).
    pub(crate) fn client(&self) -> HttpJson {
        self.client.clone()
    }

    /// Snapshot of the served state for assertions: the object is projected
    /// like a GET (the wire-only RV, stripped from the raw blob by `apply`,
    /// is re-added), never the RV-less stored blob.
    pub(crate) async fn live(&self) -> Live {
        self.snapshot().await
    }

    async fn snapshot(&self) -> Live {
        let s = self.state.lock().await;
        Live {
            object: s.projected(),
            rv: s.rv,
            injects: s.injects.clone(),
            gets: s.gets,
            patches: s.patches.clone(),
            watches: s.watches,
            list_items: s.list_items.clone(),
            watch_lines: s.watch_lines.clone(),
        }
    }

    /// Queue a fault for the next PATCH.
    pub(crate) async fn inject(&self, inject: Inject) {
        self.state.lock().await.injects.push_back(inject);
    }

    /// Replace the live object wholesale (delete / re-create from
    /// outside): the old revision dies with the old instance.
    pub(crate) async fn replace(&self, object: Option<Value>) {
        let mut s = self.state.lock().await;
        s.rv += 1;
        s.object = object.map(|mut v| {
            v["metadata"]["resourceVersion"] = json!(s.rv.to_string());
            v
        });
    }
}

/// Bind the fake apiserver on a loopback port serving `live`.
pub(crate) async fn fake_agent_api(live: Live) -> FakeAgentApi {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let state = Arc::new(Mutex::new(live));
    let shared = Arc::clone(&state);
    let acceptor = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let req = read_request(&mut sock).await;
            let (code, body, lines) = handle(&shared, req).await;
            if code == 0 {
                let _ = sock.shutdown().await; // Inject::Close
                continue;
            }
            if let Some(lines) = lines {
                let head = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                            Connection: close\r\n\r\n";
                let _ = sock.write_all(head.as_bytes()).await;
                for line in lines {
                    let _ = sock.write_all(format!("{line}\n").as_bytes()).await;
                }
                let _ = sock.flush().await;
                let _ = sock.shutdown().await;
                continue;
            }
            let reason = match code {
                200 => "OK",
                404 => "Not Found",
                409 => "Conflict",
                _ => "Service Unavailable",
            };
            let payload = body.unwrap_or_else(|| json!({"kind": "Status", "code": code}));
            let text = payload.to_string();
            let head = format!(
                "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{text}",
                text.len()
            );
            let _ = sock.write_all(head.as_bytes()).await;
            let _ = sock.flush().await;
            let _ = sock.shutdown().await;
        }
    });
    let client = HttpJson::parse_url(&format!("http://127.0.0.1:{port}")).unwrap();
    FakeAgentApi {
        client,
        state,
        _acceptor: acceptor,
    }
}

/// `(method, path, parsed body)` of one request; the body is `None` for
/// GET / a non-JSON payload.
async fn read_request(sock: &mut TcpStream) -> Option<(String, String, Option<Value>)> {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let head_end = loop {
        if let Some(p) = crate::framing::find_subsequence(&raw, b"\r\n\r\n") {
            break p + 4;
        }
        let n = sock.read(&mut buf).await.ok()?;
        if n == 0 {
            return None;
        }
        raw.extend_from_slice(&buf[..n]);
    };
    let head = String::from_utf8_lossy(&raw[..head_end]).to_string();
    let mut lines = head.lines();
    let mut first = lines.next()?.split_whitespace();
    let method = first.next()?.to_string();
    let path = first.next()?.to_string();
    let len = head
        .lines()
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    while raw.len() < head_end + len {
        let n = sock.read(&mut buf).await.ok()?;
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&buf[..n]);
    }
    let body = serde_json::from_slice(&raw[head_end..]).ok();
    Some((method, path, body))
}

/// Route one request. `(0, _, None)` = drop the connection.
async fn handle(
    state: &Arc<Mutex<Live>>,
    req: Option<(String, String, Option<Value>)>,
) -> (u16, Option<Value>, Option<Vec<String>>) {
    let Some((method, path, body)) = req else {
        return (400, None, None);
    };
    let mut s = state.lock().await;
    if method == "GET" && path.contains("watch=1") {
        s.watches += 1;
        let lines = s.watch_lines.iter().map(|e| e.to_string()).collect();
        return (200, None, Some(lines));
    }
    if method == "GET" && path.split('?').next() == Some(AGENTS_PATH) {
        return (
            200,
            Some(json!({
                "apiVersion": "init-pro.io/v1", "kind": "AgentList",
                "metadata": {"resourceVersion": s.rv.to_string()},
                "items": s.list_items,
            })),
            None,
        );
    }
    if method == "GET" {
        s.gets += 1;
        return match s.projected() {
            Some(v) => (200, Some(v), None),
            None => (404, None, None),
        };
    }
    if method == "PATCH" {
        let Some(patch) = body else {
            return (400, None, None);
        };
        s.patches.push(patch.clone());
        let inject = s.injects.pop_front();
        match inject {
            Some(Inject::Close) => return (0, None, None),
            Some(Inject::Reject(code)) => return (code, None, None),
            Some(Inject::Hold(gate)) => {
                // The recorded PATCH stays observable while the response is
                // held: the state lock is released for the wait.
                drop(s);
                gate.notified().await;
                let mut s = state.lock().await;
                return match s.apply(&patch) {
                    Ok(v) => (200, Some(v), None),
                    Err(code) => (code, None, None),
                };
            }
            Some(Inject::WriteBefore(before)) => {
                if s.apply(&before).is_err() {
                    return (500, None, None);
                }
            }
            Some(Inject::ReplaceBefore(replacement)) => {
                // Delete + re-create: the old object dies (its RV with
                // it) and the new instance is stored at a fresh revision.
                s.rv += 1;
                let mut v = replacement;
                v["metadata"]["resourceVersion"] = json!(s.rv.to_string());
                s.object = Some(v);
            }
            None => {}
        }
        return match s.apply(&patch) {
            Ok(v) => (200, Some(v), None),
            Err(code) => (code, None, None),
        };
    }
    (405, None, None)
}
