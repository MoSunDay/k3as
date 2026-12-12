//! Pure HTTP health & model-inventory probe helpers for node-local `orlm`
//! instances (TODO **04-2**, extended with `/metrics` in **04-4**).
#![forbid(unsafe_code)]

use std::time::Duration;

use serde_json::Value;

use crate::http::HttpJson;

/// Parsed health verdict from `GET http://127.0.0.1:<port>/health`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LlmHealthVerdict {
    Loading,
    Warmup,
    Ready { max_context_tokens: Option<u64> },
    Swapping,
    Unhealthy(String),
}

/// Combined probe snapshot returned by [`probe_local_orlm`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LlmProbeSnapshot {
    pub verdict: LlmHealthVerdict,
    pub loaded_models: Vec<String>,
    pub resident_models: Vec<String>,
}

/// Pure parser for ORLM `/health` HTTP response `(status_code, json_body)`.
pub fn parse_health_response(code: u16, body: &Value) -> LlmHealthVerdict {
    let status = body
        .get("status")
        .or_else(|| body.get("phase"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let max_ctx = body
        .get("max_context_tokens")
        .or_else(|| body.get("maxContextTokens"))
        .and_then(Value::as_u64);

    match status.as_str() {
        "loading" | "starting" => return LlmHealthVerdict::Loading,
        "warmup" | "warming" => return LlmHealthVerdict::Warmup,
        "swapping" => return LlmHealthVerdict::Swapping,
        "ok" | "ready" if (200..300).contains(&code) => {
            return LlmHealthVerdict::Ready {
                max_context_tokens: max_ctx,
            };
        }
        _ => {}
    }
    if (200..300).contains(&code) {
        LlmHealthVerdict::Ready {
            max_context_tokens: max_ctx,
        }
    } else if code == 503 {
        LlmHealthVerdict::Loading
    } else {
        LlmHealthVerdict::Unhealthy(format!("HTTP {code} status={status:?}"))
    }
}

/// Pure parser for ORLM `/v1/models` response into `(loaded_models, resident_models)`.
pub fn parse_models_response(body: &Value) -> (Vec<String>, Vec<String>) {
    let mut loaded = Vec::new();
    let mut resident = Vec::new();
    if let Some(data) = body.get("data").and_then(Value::as_array) {
        for item in data {
            let Some(id) = item.get("id").and_then(Value::as_str) else {
                continue;
            };
            if id.is_empty() {
                continue;
            }
            let state = item
                .get("state")
                .or_else(|| item.get("status"))
                .and_then(Value::as_str)
                .unwrap_or("loaded")
                .to_ascii_lowercase();
            let on_gpu = item
                .get("loaded")
                .or_else(|| item.get("on_gpu"))
                .and_then(Value::as_bool);
            let in_ram = item
                .get("resident")
                .or_else(|| item.get("in_ram"))
                .and_then(Value::as_bool);

            if on_gpu == Some(true) || (on_gpu.is_none() && state != "resident" && state != "ram") {
                loaded.push(id.to_string());
            }
            if in_ram == Some(true) || state == "resident" || state == "ram" || on_gpu == Some(true)
            {
                resident.push(id.to_string());
            }
        }
    }
    if loaded.is_empty() {
        if let Some(arr) = body.get("loaded_models").and_then(Value::as_array) {
            loaded.extend(arr.iter().filter_map(Value::as_str).map(str::to_string));
        }
    }
    if resident.is_empty() {
        if let Some(arr) = body.get("resident_models").and_then(Value::as_array) {
            resident.extend(arr.iter().filter_map(Value::as_str).map(str::to_string));
        }
    }
    (loaded, resident)
}

/// Probe `http://127.0.0.1:<port>/health` (and `/v1/models` once ready/swapping).
pub async fn probe_local_orlm(port: u16, timeout: Duration) -> LlmProbeSnapshot {
    let Ok(client) = HttpJson::parse_url(&format!("http://127.0.0.1:{port}")) else {
        return LlmProbeSnapshot {
            verdict: LlmHealthVerdict::Unhealthy("invalid probe URL".into()),
            loaded_models: Vec::new(),
            resident_models: Vec::new(),
        };
    };
    let client = client.with_read_timeout(timeout);
    let verdict = match client.get_json("/health").await {
        Ok((code, body)) => parse_health_response(code, &body),
        Err(e) => LlmHealthVerdict::Unhealthy(e.to_string()),
    };
    let (loaded_models, resident_models) = match verdict {
        LlmHealthVerdict::Ready { .. } | LlmHealthVerdict::Swapping => {
            match client.get_json("/v1/models").await {
                Ok((code, body)) if (200..300).contains(&code) => parse_models_response(&body),
                _ => (Vec::new(), Vec::new()),
            }
        }
        _ => (Vec::new(), Vec::new()),
    };
    LlmProbeSnapshot {
        verdict,
        loaded_models,
        resident_models,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn health_and_models_parsers_cover_all_orlm_states() {
        assert_eq!(
            parse_health_response(200, &json!({"status": "ok", "max_context_tokens": 312000})),
            LlmHealthVerdict::Ready {
                max_context_tokens: Some(312_000)
            }
        );
        assert_eq!(
            parse_health_response(503, &json!({"status": "loading"})),
            LlmHealthVerdict::Loading
        );
        assert_eq!(
            parse_health_response(200, &json!({"status": "warmup"})),
            LlmHealthVerdict::Warmup
        );
        assert_eq!(
            parse_health_response(200, &json!({"status": "swapping"})),
            LlmHealthVerdict::Swapping
        );
        let (loaded, resident) = parse_models_response(&json!({
            "data": [
                {"id": "qwen4", "loaded": true, "resident": true},
                {"id": "coder", "loaded": false, "resident": true}
            ]
        }));
        assert_eq!(loaded, vec!["qwen4"]);
        assert_eq!(resident, vec!["qwen4", "coder"]);
    }
}
