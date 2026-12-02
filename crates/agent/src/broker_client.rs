//! T7.7 **D8** (Q63): the sandbox-side provider broker client of the
//! hardened `agent-runner` — the ONLY provider path of that binary:
//! `INIT_PRO_AGENT_BROKER` names the in-container per-attempt Unix socket
//! (`/broker/provider.sock`, bind-mounted by the node) and its absence is
//! [`BrokerError::NoBroker`] — FAIL CLOSED, never a direct `ChatClient`
//! fallback (the Q37 legacy direct path is the separate opencoder CLI,
//! never the hardened runner).
//!
//! Q63 realized here:
//! * the sandbox holds NO credential and opens NO network connection: every
//!   provider operation is ONE `{"op","payload"}` JSON frame over the
//!   socket, answered by `{"ok":true,"body":…}` / `{"ok":false,"error":…}`
//!   — the wire protocol of `kubelet::agent_broker` (one object per
//!   connection, EOF-framed); credentials are injected by the node-side
//!   broker on the loopback upstream leg only;
//! * the operation name is gated against `EffectivePolicy.provider_operations`
//!   BEFORE anything is sent (defense in depth + deterministic early
//!   failure; the node-side broker allowlist is the enforcement, because a
//!   sandboxed process is untrusted by definition);
//! * OpenAI-compatible adaptation: `chat/completions` requests a
//!   NON-streaming reply (the broker protocol is request/response anyway)
//!   and decodes either a `chat.completion` JSON object or an SSE
//!   `text/event-stream` body into the `LlmEvent` sequence the direct
//!   `ChatClient` emits (deltas + `Completed`); `embeddings` reuses
//!   `opencoder_llm::embed::parse_embeddings_response`.
//!
//! Body decoding (`chat.completion` / SSE / plain text -> `LlmEvent`) lives
//! in [`crate::broker_decode`]. Pure functions only + one async socket
//! exchange; no classes/OOP.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;

use crate::broker_decode::chat_events;
use opencoder_llm::event::LlmEvent;
use opencoder_llm::{ChatRequest, ChatStream};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::mpsc;

/// Sandbox env naming the in-container broker socket (`agent_sandbox::BROKER_ENV`).
pub const ENV_BROKER_SOCKET: &str = "INIT_PRO_AGENT_BROKER";
/// The chat operation = the OpenAI-compatible path RELATIVE to the
/// operator's `INIT_PRO_AGENT_BROKER_UPSTREAM` base (`…/v1`), so the
/// broker POSTs `…/v1/chat/completions`. The same string is the policy
/// token in `INIT_PRO_AGENT_BROKER_OPS` / `spec.policy.providerOperations`.
pub const OP_CHAT: &str = "chat/completions";
/// The embeddings operation (`…/v1/embeddings`).
pub const OP_EMBEDDINGS: &str = "embeddings";
/// `ChatStream::backend` label of the broker client.
pub const BACKEND_LABEL: &str = "broker";
/// Reply cap (the node broker caps the upstream body at 8 MiB; the frame
/// adds the JSON envelope — anything larger is a protocol violation).
const MAX_REPLY_BYTES: u64 = 16 * 1024 * 1024;
/// Whole-exchange budget (connect + write + read-to-EOF). The node broker
/// allows 120 s per upstream leg; the client budget is strictly larger so
/// the broker's own verdict (not a client-side cutoff) is what surfaces.
pub const DEFAULT_EXCHANGE_BUDGET: Duration = Duration::from_secs(150);
/// Event channel capacity (mirrors `ChatClient::chat_stream`).
const EVENT_CHANNEL: usize = 128;

/// Pure, FAIL-CLOSED env interpretation (Q63): ONLY a non-empty
/// `INIT_PRO_AGENT_BROKER` value names the per-attempt broker socket;
/// unset/blank => [`BrokerError::NoBroker`]. There is deliberately no
/// `Direct` arm: the hardened `agent-runner` has no direct provider path
/// (the Q37 legacy path is the separate opencoder CLI, never this binary),
/// so a missing broker stops the session before any config/credential
/// read or network I/O.
pub fn broker_socket_from_env(socket: Option<&str>) -> Result<PathBuf, BrokerError> {
    socket
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .ok_or(BrokerError::NoBroker)
}

/// Failure modes of the broker client (all secret-free by construction:
/// reasons carry op names / io errors only, never payload or credentials).
#[derive(Debug, thiserror::Error)]
pub enum BrokerError {
    /// The sandbox env names no broker socket (unset/blank
    /// `INIT_PRO_AGENT_BROKER`). Q63 fail-closed: the hardened runner
    /// never falls back to a direct provider client.
    #[error(
        "no provider broker for this attempt: INIT_PRO_AGENT_BROKER is unset or blank \
         (Q63 fail-closed; the hardened agent-runner has no direct provider path and \
         never reads a credential itself)"
    )]
    NoBroker,
    /// The op is outside `EffectivePolicy.provider_operations` (Q63 deny).
    #[error(
        "provider operation \"{0}\" is denied by the agent action policy (Q63): it is not in the \
         operator baseline INIT_PRO_AGENT_BROKER_OPS, or spec.policy.providerOperations narrowed \
         it away (policies may only narrow)"
    )]
    PolicyDenied(String),
    /// The broker answered `{"ok":false}` (allowlist deny or upstream failure).
    #[error("broker refused {op:?}: {reason}")]
    Refused { op: String, reason: String },
    /// The reply was not the `{"ok":…}` envelope or exceeded the cap.
    #[error("broker protocol error: {0}")]
    Protocol(String),
    /// Connect/write/read failure on the socket.
    #[error("broker exchange failed: {0}")]
    Io(String),
}

/// Central provider-operation gate (Q63): `Err` unless `op` is in the
/// effective set. Pure; the same decision the runner takes for chat AND embed.
pub fn gate_operation(allowed: &BTreeSet<String>, op: &str) -> Result<(), BrokerError> {
    if allowed.contains(op) {
        Ok(())
    } else {
        Err(BrokerError::PolicyDenied(op.to_string()))
    }
}

/// The request frame: `{"op":…,"payload":…}` (payload defaults to `{}`).
pub fn request_frame(op: &str, payload: &Value) -> Vec<u8> {
    json!({ "op": op, "payload": payload })
        .to_string()
        .into_bytes()
}

/// Parse the single JSON reply: `{"ok":true,"body":…}` -> `Ok(body)`;
/// `{"ok":false,"error":"…"}` -> [`BrokerError::Refused`]; anything else
/// (non-JSON, missing fields, both flags absent) -> [`BrokerError::Protocol`].
pub fn parse_reply(raw: &[u8], op: &str) -> Result<Value, BrokerError> {
    let v: Value = serde_json::from_slice(raw)
        .map_err(|e| BrokerError::Protocol(format!("reply is not JSON ({e})")))?;
    match v.get("ok").and_then(Value::as_bool) {
        Some(true) => v
            .get("body")
            .cloned()
            .ok_or_else(|| BrokerError::Protocol("ok reply without a body".to_string())),
        Some(false) => Err(BrokerError::Refused {
            op: op.to_string(),
            reason: v
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unspecified reason")
                .to_string(),
        }),
        _ => Err(BrokerError::Protocol(
            "reply without a boolean ok field".to_string(),
        )),
    }
}

/// ONE broker exchange: connect, write the frame, half-close, read the
/// single reply to EOF (bounded by `budget` and [`MAX_REPLY_BYTES`]).
/// The frame carries NO credential: the sandbox has none (Q63).
pub async fn exchange(
    socket: &Path,
    op: &str,
    payload: &Value,
    budget: Duration,
) -> Result<Value, BrokerError> {
    let io_err = |e: std::io::Error| BrokerError::Io(e.to_string());
    let mut conn = tokio::time::timeout(budget, UnixStream::connect(socket))
        .await
        .map_err(|_| BrokerError::Io("connect timed out".to_string()))?
        .map_err(io_err)?;
    conn.write_all(&request_frame(op, payload))
        .await
        .map_err(io_err)?;
    conn.shutdown().await.map_err(io_err)?;
    let mut buf = Vec::new();
    tokio::time::timeout(
        budget,
        (&mut conn).take(MAX_REPLY_BYTES).read_to_end(&mut buf),
    )
    .await
    .map_err(|_| BrokerError::Io("reply read timed out".to_string()))?
    .map_err(io_err)?;
    if buf.len() as u64 >= MAX_REPLY_BYTES {
        return Err(BrokerError::Protocol(
            "reply exceeds the size cap".to_string(),
        ));
    }
    parse_reply(&buf, op)
}

/// The non-streaming chat payload: the `ChatRequest` body with `stream`
/// forced to `false` and the SSE-only `stream_options` dropped. Model,
/// messages, tools, tool_choice, temperature, max_tokens, reasoning_effort
/// and cache_salt ride verbatim (the broker forwards the JSON as-is).
pub fn chat_payload(req: &ChatRequest) -> Value {
    let mut body = req.to_body();
    body["stream"] = Value::Bool(false);
    if let Some(obj) = body.as_object_mut() {
        obj.remove("stream_options");
    }
    body
}

/// The `ChatStream` over the per-attempt broker socket. Every call is one
/// `exchange`; the op is policy-gated synchronously so a denial surfaces
/// before any socket I/O (deterministic, auditable, secret-free).
pub struct BrokerChatClient {
    socket: PathBuf,
    allowed: BTreeSet<String>,
    budget: Duration,
}

impl BrokerChatClient {
    /// `eff.provider_operations` is the effective (narrowed) policy — the
    /// ONLY set this client may ever ask the broker for.
    pub fn new(socket: impl Into<PathBuf>, eff: &api::agent_policy::EffectivePolicy) -> Self {
        Self::with_budget(socket, eff, DEFAULT_EXCHANGE_BUDGET)
    }

    /// [`new`] with an explicit exchange budget (tests).
    pub fn with_budget(
        socket: impl Into<PathBuf>,
        eff: &api::agent_policy::EffectivePolicy,
        budget: Duration,
    ) -> Self {
        Self {
            socket: socket.into(),
            allowed: eff.provider_operations.clone(),
            budget,
        }
    }
}

impl ChatStream for BrokerChatClient {
    fn chat_stream(&self, req: ChatRequest) -> Result<mpsc::Receiver<LlmEvent>> {
        gate_operation(&self.allowed, OP_CHAT).map_err(anyhow::Error::from)?;
        let (tx, rx) = mpsc::channel(EVENT_CHANNEL);
        let payload = chat_payload(&req);
        let (socket, budget) = (self.socket.clone(), self.budget);
        tokio::spawn(async move {
            let decoded = match exchange(&socket, OP_CHAT, &payload, budget).await {
                Ok(body) => chat_events(&body),
                Err(e) => Err(e.to_string()),
            };
            match decoded {
                Ok(events) => {
                    for ev in events {
                        if tx.send(ev).await.is_err() {
                            break; // consumer gone
                        }
                    }
                }
                Err(msg) => {
                    let _ = tx.send(LlmEvent::Error(msg)).await;
                }
            }
        });
        Ok(rx)
    }

    fn backend(&self) -> &'static str {
        BACKEND_LABEL
    }

    fn embed(&self, texts: &[String], model: &str) -> Result<Vec<Vec<f32>>> {
        gate_operation(&self.allowed, OP_EMBEDDINGS).map_err(anyhow::Error::from)?;
        let payload = json!({ "model": model, "input": texts });
        let (socket, budget) = (self.socket.clone(), self.budget);
        let run = async move {
            let body = exchange(&socket, OP_EMBEDDINGS, &payload, budget)
                .await
                .map_err(anyhow::Error::from)?;
            let raw = match body {
                Value::String(s) => s,
                other => other.to_string(),
            };
            opencoder_llm::embed::parse_embeddings_response(raw.as_bytes())
        };
        // Sync trait method over an async exchange: mirror the direct
        // client's `embeddings_via` runtime strategy.
        match tokio::runtime::Handle::try_current() {
            Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(|| handle.block_on(run))
            }
            _ => std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(anyhow::Error::from)?;
                rt.block_on(run)
            })
            .join()
            .map_err(|_| anyhow::anyhow!("embeddings worker thread panicked"))?,
        }
    }
}
