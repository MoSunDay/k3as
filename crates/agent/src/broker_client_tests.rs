//! T7.7 D8 (Q63) unit evidence for the sandbox-side broker client: frame
//! shape, reply envelope parsing, the central op gate, the non-streaming
//! chat payload, the `chat.completion`/SSE/plain-text decoder, and a REAL
//! `UnixListener` fake-broker round trip through `BrokerChatClient` (the
//! frame carries no credential, by construction). Fail-closed socket
//! selection lives in `broker_fail_closed_tests.rs` (file-size split).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use api::agent_policy::{EffectivePolicy, SandboxLimits};
use opencoder_llm::{ChatRequest, ChatStream, LlmEvent};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::broker_client::{
    chat_payload, exchange, gate_operation, parse_reply, request_frame, BrokerChatClient,
    BrokerError, BACKEND_LABEL, OP_CHAT, OP_EMBEDDINGS,
};
use crate::broker_decode::chat_events;

fn eff(ops: &[&str]) -> EffectivePolicy {
    EffectivePolicy {
        tools: BTreeSet::new(),
        provider_operations: ops.iter().map(|s| s.to_string()).collect(),
        binds: Vec::new(),
        limits: SandboxLimits {
            cpu_millis: 500,
            memory_bytes: 256 * 1024 * 1024,
            pids_max: 64,
        },
        uid: 1000,
        gid: 1000,
    }
}

fn req() -> ChatRequest {
    ChatRequest {
        purpose: opencoder_llm::RequestPurpose::Conversation,
        model: "fake-model".to_string(),
        messages: vec![opencoder_core::Message::user("m1", "hi")],
        tools: vec![],
        tool_choice: None,
        temperature: Some(0.3),
        max_tokens: None,
        reasoning_effort: None,
        cache_salt: None,
    }
}

const COMPLETION: &str = r#"{"id":"chatcmpl-1","object":"chat.completion","model":"fake-model",
  "choices":[{"index":0,"message":{"role":"assistant","content":"echo: hello"},"finish_reason":"stop"}],
  "usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#;

fn tmp_sock(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "init-pro-broker-client-{tag}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("provider.sock")
}

/// Fake node-side broker: ONE connection per exchange (one JSON object to
/// EOF), records every frame it saw, answers with `replies` in order.
/// Returns the receiver of the recorded frames.
async fn fake_broker(
    socket: &Path,
    replies: Vec<Value>,
) -> tokio::sync::mpsc::UnboundedReceiver<Vec<u8>> {
    let listener = tokio::net::UnixListener::bind(socket).unwrap();
    let (seen_tx, seen_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    tokio::spawn(async move {
        for reply in replies {
            let Ok((mut conn, _)) = listener.accept().await else {
                break;
            };
            let mut buf = Vec::new();
            let _ = (&mut conn).take(1 << 20).read_to_end(&mut buf).await;
            let _ = seen_tx.send(buf);
            let _ = conn.write_all(reply.to_string().as_bytes()).await;
            let _ = conn.shutdown().await;
        }
    });
    seen_rx
}

fn completed_text(events: &[LlmEvent]) -> Option<&str> {
    events.iter().find_map(|e| match e {
        LlmEvent::Completed { text, .. } => Some(text.as_str()),
        _ => None,
    })
}

// --- pure pieces ---------------------------------------------------------------

#[test]
fn request_frame_is_exactly_op_and_payload() {
    let frame = request_frame(OP_CHAT, &json!({ "model": "m", "stream": false }));
    let v: Value = serde_json::from_slice(&frame).unwrap();
    assert_eq!(
        v,
        json!({ "op": "chat/completions", "payload": { "model": "m", "stream": false } })
    );
    // No newline / framing bytes: EOF-delimited.
    assert!(!frame.ends_with(b"\n"));
    // No credential keys can ever appear in the envelope.
    for key in ["api_key", "apiKey", "Authorization", "token"] {
        assert!(!v.to_string().contains(key), "frame carries {key}");
    }
}

#[test]
fn parse_reply_handles_ok_denied_and_malformed() {
    let ok = parse_reply(br#"{"ok":true,"body":{"echo":"hi"}}"#, OP_CHAT).unwrap();
    assert_eq!(ok, json!({"echo":"hi"}));
    let denied = parse_reply(
        br#"{"ok":false,"error":"operation not allowlisted: evil"}"#,
        "evil",
    )
    .unwrap_err();
    match &denied {
        BrokerError::Refused { op, reason } => {
            assert_eq!(op, "evil");
            assert_eq!(reason, "operation not allowlisted: evil");
        }
        other => panic!("expected Refused, got {other:?}"),
    }
    // A string body survives verbatim (SSE / plain text rides this shape).
    let text = parse_reply(br#"{"ok":true,"body":"data: {}\n\n"}"#, OP_CHAT).unwrap();
    assert_eq!(text, json!("data: {}\n\n"));
    for raw in [
        &b"not json"[..],
        br#"{"body":{}}"#,
        br#"{"ok":true}"#,
        br#"{"ok":"yes","body":{}}"#,
        br#"[]"#,
    ] {
        assert!(
            matches!(parse_reply(raw, OP_CHAT), Err(BrokerError::Protocol(_))),
            "raw {raw:?} must be a Protocol error"
        );
    }
}

#[test]
fn gate_is_the_effective_policy_membership_test() {
    let allowed = eff(&[OP_CHAT]).provider_operations;
    assert!(gate_operation(&allowed, OP_CHAT).is_ok());
    let err = gate_operation(&allowed, OP_EMBEDDINGS).unwrap_err();
    match &err {
        BrokerError::PolicyDenied(op) => {
            assert_eq!(op, OP_EMBEDDINGS);
            // Deterministic + actionable wording (Q63: policies may only narrow).
            let msg = err.to_string();
            assert!(
                msg.contains("denied by the agent action policy")
                    && msg.contains("policies may only narrow"),
                "{msg}"
            );
        }
        other => panic!("expected PolicyDenied, got {other:?}"),
    }
    // An empty effective set (operator baseline without broker ops) denies everything.
    assert!(gate_operation(&BTreeSet::new(), OP_CHAT).is_err());
}

#[test]
fn chat_payload_is_non_streaming_and_keeps_the_request() {
    let body = chat_payload(&req());
    assert_eq!(body["stream"], Value::Bool(false));
    assert!(
        body.get("stream_options").is_none(),
        "stream_options is SSE-only"
    );
    assert_eq!(body["model"], "fake-model");
    assert_eq!(body["temperature"], json!(0.3));
    assert_eq!(body["messages"][0]["content"], "hi");
    // to_body() starts as a streaming request: the flip is what the fn does.
    assert_eq!(req().to_body()["stream"], Value::Bool(true));
}

// --- decoder -------------------------------------------------------------------

#[test]
fn decode_chat_completion_object() {
    let events = chat_events(&serde_json::from_str(COMPLETION).unwrap()).unwrap();
    let deltas: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            LlmEvent::TextDelta(t) => Some(t.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(deltas, vec!["echo: hello"]);
    match events.last() {
        Some(LlmEvent::Completed {
            text,
            tool_calls,
            usage,
        }) => {
            assert_eq!(text, "echo: hello");
            assert!(tool_calls.is_empty());
            let u = usage.as_ref().unwrap();
            assert_eq!((u.input_tokens, u.output_tokens, u.total_tokens), (3, 2, 5));
        }
        other => panic!("expected Completed, got {other:?}"),
    }
}

#[test]
fn decode_sse_text_body_including_tool_calls() {
    let sse = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"think\"}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ec\"}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ho\"}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\"}},{\"index\":0,\"function\":{\"arguments\":\"\\\"a.txt\\\"}\"}}]}}]}\n\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":1,\"total_tokens\":8}}\n\n",
        "data: [DONE]\n\n",
    );
    let events = chat_events(&Value::String(sse.to_string())).unwrap();
    let text: String = events
        .iter()
        .filter_map(|e| match e {
            LlmEvent::TextDelta(t) => Some(t.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "echo");
    assert!(events
        .iter()
        .any(|e| matches!(e, LlmEvent::ReasoningDelta(r) if r == "think")));
    match events.last() {
        Some(LlmEvent::Completed {
            text,
            tool_calls,
            usage,
        }) => {
            assert_eq!(text, "echo");
            assert_eq!(tool_calls.len(), 1);
            assert_eq!(tool_calls[0].name, "read");
            assert_eq!(tool_calls[0].id, "call_1");
            assert_eq!(tool_calls[0].input, json!({"path": "a.txt"}));
            assert_eq!(usage.as_ref().map(|u| u.total_tokens), Some(8));
        }
        other => panic!("expected Completed, got {other:?}"),
    }
}

#[test]
fn decode_plain_error_empty_and_unrecognized_bodies() {
    let plain = chat_events(&Value::String("just text".to_string())).unwrap();
    assert_eq!(completed_text(&plain), Some("just text"));
    let err = chat_events(&json!({"error": {"message": "boom"}})).unwrap_err();
    assert!(err.contains("boom"), "{err}");
    assert!(chat_events(&Value::String("  ".to_string())).is_err());
    assert!(chat_events(&Value::Null).is_err());
    assert!(chat_events(&json!({"choices": "not-an-array"})).is_err());
    // Malformed tool-call arguments are kept verbatim instead of dropped.
    let bad = json!({"choices":[{"message":{"role":"assistant","content":null,
        "tool_calls":[{"id":"c","type":"function","function":{"name":"bash","arguments":"{not json"}}]}}]});
    let events = chat_events(&bad).unwrap();
    match events.last() {
        Some(LlmEvent::Completed { tool_calls, .. }) => {
            assert_eq!(
                tool_calls[0].input,
                json!({ "_raw_arguments": "{not json" })
            );
        }
        other => panic!("expected Completed, got {other:?}"),
    }
}

// --- real socket round trips ---------------------------------------------------

#[tokio::test]
async fn chat_round_trip_through_a_fake_broker_yields_completed() {
    let socket = tmp_sock("chat");
    let reply = json!({ "ok": true, "body": serde_json::from_str::<Value>(COMPLETION).unwrap() });
    let mut seen = fake_broker(&socket, vec![reply]).await;
    let client = BrokerChatClient::with_budget(&socket, &eff(&[OP_CHAT]), Duration::from_secs(10));
    assert_eq!(client.backend(), BACKEND_LABEL);
    let mut rx = client.chat_stream(req()).unwrap();
    let mut events = Vec::new();
    while let Some(ev) = rx.recv().await {
        events.push(ev);
    }
    assert_eq!(completed_text(&events), Some("echo: hello"), "{events:?}");
    assert!(
        events.iter().all(|e| !matches!(e, LlmEvent::Error(_))),
        "{events:?}"
    );
    let frame = seen.try_recv().expect("the broker saw exactly one frame");
    let v: Value = serde_json::from_slice(&frame).unwrap();
    assert_eq!(v["op"], OP_CHAT);
    assert_eq!(v["payload"]["stream"], Value::Bool(false));
    assert_eq!(v["payload"]["messages"][0]["content"], "hi");
    let _ = std::fs::remove_dir_all(socket.parent().unwrap());
}

#[tokio::test]
async fn broker_denial_becomes_an_llm_error_event() {
    let socket = tmp_sock("deny");
    let reply = json!({ "ok": false, "error": "operation not allowlisted: chat/completions" });
    let mut _seen = fake_broker(&socket, vec![reply]).await;
    let client = BrokerChatClient::with_budget(&socket, &eff(&[OP_CHAT]), Duration::from_secs(10));
    let mut rx = client.chat_stream(req()).unwrap();
    let mut events = Vec::new();
    while let Some(ev) = rx.recv().await {
        events.push(ev);
    }
    match events.as_slice() {
        [LlmEvent::Error(msg)] => assert!(
            msg.contains("not allowlisted") && msg.contains("chat/completions"),
            "{msg}"
        ),
        other => panic!("expected one Error event, got {other:?}"),
    }
    let _ = std::fs::remove_dir_all(socket.parent().unwrap());
}

#[tokio::test]
async fn policy_gate_fails_before_any_socket_io() {
    // No broker is listening at all: the denial must come from the gate.
    let socket = tmp_sock("gate");
    let client = BrokerChatClient::with_budget(&socket, &eff(&[]), Duration::from_secs(10));
    let err = client.chat_stream(req()).unwrap_err();
    assert!(
        err.to_string()
            .contains("denied by the agent action policy"),
        "{err:#}"
    );
    let err = client.embed(&["x".to_string()], "m").unwrap_err();
    assert!(
        err.to_string()
            .contains("denied by the agent action policy"),
        "{err:#}"
    );
    assert!(!socket.exists());
    let _ = std::fs::remove_dir_all(socket.parent().unwrap());
}

#[tokio::test]
async fn missing_broker_is_a_plain_io_failure() {
    let socket = tmp_sock("missing");
    let client = BrokerChatClient::with_budget(&socket, &eff(&[OP_CHAT]), Duration::from_secs(10));
    let err = exchange(&socket, OP_CHAT, &json!({}), Duration::from_secs(5))
        .await
        .unwrap_err();
    assert!(matches!(err, BrokerError::Io(_)), "{err:?}");
    // Through the ChatStream surface the same failure is one Error event.
    let mut rx = client.chat_stream(req()).unwrap();
    let mut events = Vec::new();
    while let Some(ev) = rx.recv().await {
        events.push(ev);
    }
    match events.as_slice() {
        [LlmEvent::Error(msg)] => assert!(msg.contains("broker exchange failed"), "{msg}"),
        other => panic!("expected one Error event, got {other:?}"),
    }
    let _ = std::fs::remove_dir_all(socket.parent().unwrap());
}

// `embed` is a SYNC trait method: on a multi-thread runtime it uses
// `block_in_place` (the direct client's `embeddings_via` strategy), so the
// fake broker's accept loop keeps running on the second worker. On the
// default current-thread flavor the fake broker would never be polled.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn embed_round_trip_through_a_fake_broker() {
    let socket = tmp_sock("embed");
    let reply =
        json!({ "ok": true, "body": { "data": [ { "index": 0, "embedding": [0.1, 0.2] } ] } });
    let mut seen = fake_broker(&socket, vec![reply]).await;
    let client =
        BrokerChatClient::with_budget(&socket, &eff(&[OP_EMBEDDINGS]), Duration::from_secs(10));
    let vecs = client.embed(&["x".to_string()], "fake-model").unwrap();
    assert_eq!(vecs, vec![vec![0.1_f32, 0.2_f32]]);
    let v: Value = serde_json::from_slice(&seen.try_recv().unwrap()).unwrap();
    assert_eq!(v["op"], OP_EMBEDDINGS);
    assert_eq!(
        v["payload"],
        json!({ "model": "fake-model", "input": ["x"] })
    );
    let _ = std::fs::remove_dir_all(socket.parent().unwrap());
}
