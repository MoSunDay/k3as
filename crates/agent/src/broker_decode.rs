//! T7.7 **D8** (Q63): decode the broker `body` of a `chat/completions`
//! exchange into the `LlmEvent` sequence the direct `ChatClient` emits —
//! a non-streaming `chat.completion` JSON object (what the client asks
//! for), an SSE `text/event-stream` string (some OpenAI-compatible servers
//! stream regardless), or a plain-text body. Pure functions; split from
//! `broker_client.rs` to respect the 400-line file cap.

use opencoder_llm::event::{LlmEvent, Usage};
use opencoder_llm::sse::{parse_chunk, SseDecoder};
use opencoder_llm::tool_call::{CompletedToolCall, ToolAccumulator};
use serde_json::{json, Value};

/// OpenAI `usage` block -> [`Usage`] (same normalization as the direct
/// client: prompt/completion/total + the prompt-caching aliases).
fn parse_usage(u: &Value) -> Usage {
    fn get(obj: &Value, keys: &[&str]) -> Option<u64> {
        keys.iter().find_map(|k| {
            obj.get(*k)
                .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f as u64)))
        })
    }
    let input_tokens = get(u, &["prompt_tokens"]).unwrap_or_default();
    let output_tokens = get(u, &["completion_tokens"]).unwrap_or_default();
    let total_tokens = get(u, &["total_tokens"])
        .filter(|&t| t != 0)
        .unwrap_or(input_tokens.saturating_add(output_tokens));
    let cache_read_tokens = get(u, &["cache_read_input_tokens", "cache_read"])
        .or_else(|| {
            u.get("prompt_tokens_details")
                .and_then(|d| get(d, &["cached_tokens"]))
        })
        .unwrap_or_default();
    let cache_creation_tokens =
        get(u, &["cache_creation_input_tokens", "cache_write"]).unwrap_or_default();
    let reasoning_tokens = get(u, &["reasoning_tokens"])
        .or_else(|| {
            u.get("completion_tokens_details")
                .and_then(|d| get(d, &["reasoning_tokens"]))
        })
        .unwrap_or_default();
    Usage {
        reasoning_tokens,
        input_tokens,
        output_tokens,
        total_tokens,
        cache_read_tokens,
        cache_creation_tokens,
    }
}

/// A completed `message.tool_calls[]` entry (`function.arguments` is a JSON
/// string; a malformed one is kept verbatim under `_raw_arguments`).
fn completed_call(tc: &Value) -> Option<CompletedToolCall> {
    let function = tc.get("function")?;
    Some(CompletedToolCall {
        id: tc
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        name: function
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        input: match function.get("arguments").and_then(Value::as_str) {
            Some(raw) if !raw.trim().is_empty() => {
                serde_json::from_str(raw).unwrap_or_else(|_| json!({ "_raw_arguments": raw }))
            }
            _ => json!({}),
        },
    })
}

/// Assistant text of a non-streaming `message` (string content or the
/// structured `{type:"text"}` content-array form).
fn message_text(msg: &Value) -> String {
    match msg.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .filter(|i| i.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|i| i.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

/// Non-streaming `chat.completion` object -> `TextDelta` + `Completed`.
fn completion_events(obj: &Value) -> Result<Vec<LlmEvent>, String> {
    let choices = obj
        .get("choices")
        .and_then(Value::as_array)
        .ok_or("chat completion has no choices")?;
    let mut events = Vec::new();
    let mut text = String::new();
    let mut tool_calls = Vec::new();
    for choice in choices {
        let Some(msg) = choice.get("message") else {
            continue;
        };
        if let Some(r) = msg
            .get("reasoning_content")
            .and_then(Value::as_str)
            .filter(|r| !r.is_empty())
        {
            events.push(LlmEvent::ReasoningDelta(r.to_string()));
        }
        text.push_str(&message_text(msg));
        if let Some(calls) = msg.get("tool_calls").and_then(Value::as_array) {
            tool_calls.extend(calls.iter().filter_map(completed_call));
        }
    }
    if !text.is_empty() {
        events.push(LlmEvent::TextDelta(text.clone()));
    }
    events.push(LlmEvent::Completed {
        text,
        tool_calls,
        usage: obj.get("usage").filter(|u| u.is_object()).map(parse_usage),
    });
    Ok(events)
}

/// SSE `text/event-stream` body -> deltas + one `Completed` (the frames
/// were fully buffered by the broker, so this is a pure decode).
fn sse_events(text: &str) -> Result<Vec<LlmEvent>, String> {
    let mut decoder = SseDecoder::new();
    decoder
        .push(text.as_bytes())
        .map_err(|e| format!("sse decode: {e}"))?;
    let mut frames = decoder.drain();
    frames.extend(decoder.flush_remaining());
    let mut events = Vec::new();
    let mut tools = ToolAccumulator::default();
    let mut text_buf = String::new();
    let mut usage = None;
    for frame in &frames {
        let Some(obj) = parse_chunk(frame) else {
            return Err(format!("SSE frame is not JSON: {}", truncate(frame)));
        };
        if let Some(e) = obj.get("error") {
            return Err(format!("provider error: {e}"));
        }
        if let Some(u) = obj.get("usage").filter(|u| u.is_object()) {
            usage = Some(parse_usage(u));
        }
        for choice in obj
            .get("choices")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let delta = choice.get("delta").cloned().unwrap_or(Value::Null);
            if let Some(r) = delta
                .get("reasoning_content")
                .and_then(Value::as_str)
                .filter(|r| !r.is_empty())
            {
                events.push(LlmEvent::ReasoningDelta(r.to_string()));
            }
            if let Some(c) = delta.get("content").and_then(Value::as_str) {
                if !c.is_empty() {
                    text_buf.push_str(c);
                    events.push(LlmEvent::TextDelta(c.to_string()));
                }
            }
            for tc in delta
                .get("tool_calls")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let function = tc.get("function");
                events.extend(
                    tools.apply(
                        tc.get("index").and_then(Value::as_u64).unwrap_or(0) as usize,
                        tc.get("id").and_then(Value::as_str),
                        function.and_then(|f| f.get("name")).and_then(Value::as_str),
                        function
                            .and_then(|f| f.get("arguments"))
                            .and_then(Value::as_str),
                    ),
                );
            }
        }
    }
    let tool_calls = tools.finish_all().map_err(|e| e.to_string())?;
    events.push(LlmEvent::Completed {
        text: text_buf,
        tool_calls,
        usage,
    });
    Ok(events)
}

/// SSE bodies start with a `data:` field (leading whitespace tolerated) or
/// carry one after a line break; a plain text merely containing "data:" is
/// NOT an SSE body.
fn is_sse(text: &str) -> bool {
    text.trim_start().starts_with("data:") || text.contains("\ndata:") || text.contains("\r\ndata:")
}

fn truncate(s: &str) -> String {
    s.chars().take(120).collect()
}

/// Decode the broker `body` into the `LlmEvent` sequence: a `chat.completion`
/// object, an SSE `text/event-stream` string, or a plain-text string.
pub fn chat_events(body: &Value) -> Result<Vec<LlmEvent>, String> {
    match body {
        Value::Object(_) if body.get("choices").is_some() => completion_events(body),
        Value::Object(_) if body.get("error").is_some() => {
            Err(format!("provider error: {}", body["error"]))
        }
        Value::String(text) if is_sse(text) => sse_events(text),
        Value::String(text) if text.trim().is_empty() => {
            Err("provider returned an empty body".to_string())
        }
        Value::String(text) => {
            let t = text.to_string();
            Ok(vec![
                LlmEvent::TextDelta(t.clone()),
                LlmEvent::Completed {
                    text: t,
                    tool_calls: Vec::new(),
                    usage: None,
                },
            ])
        }
        other => Err(format!(
            "unrecognized provider body: {}",
            truncate(&other.to_string())
        )),
    }
}
