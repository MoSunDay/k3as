//! Local HTTP readiness, `/v1/models` residency, and Prometheus `/metrics`
//! probing for node-managed ORLM instances (TODO **04-2** / **04-4**).
#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::time::Duration;

use api::llm::LlmMetrics;
use serde_json::Value;

use crate::http::HttpJson;
use crate::llms_metrics::{merge_metrics, parse_orlm_metrics};

/// Pure classification of one `/health` probe response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LlmHealthVerdict {
    Loading,
    Warmup,
    Ready {
        max_context_tokens: Option<u64>,
        loaded_models: Vec<String>,
        ram_models: Vec<String>,
    },
    Swapping,
    Unhealthy(String),
}

/// Combined `/health` + `/v1/models` + `/metrics` observation for one probe tick.
#[derive(Clone, Debug, PartialEq)]
pub struct LlmProbeSnapshot {
    pub verdict: LlmHealthVerdict,
    pub loaded_models: Vec<String>,
    pub resident_models: Vec<String>,
    pub metrics: Option<LlmMetrics>,
}

fn string_array(body: &Value, key: &str) -> Vec<String> {
    body.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Pure classifier mapping `(http_status, json_body)` from ORLM `GET /health`
/// into an [`LlmHealthVerdict`]. Supports both multi-model ORLM (`9190961c`:
/// `loaded_models`, `ram_models`, `active_model`) and legacy single-model ORLM.
pub fn parse_health_response(code: u16, body: &Value) -> LlmHealthVerdict {
    let status = body
        .get("status")
        .or_else(|| body.get("state"))
        .and_then(Value::as_str)
        .map(str::to_ascii_lowercase);
    let max_ctx = body
        .get("max_context_tokens")
        .or_else(|| body.get("maxContextTokens"))
        .and_then(Value::as_u64);
    let loaded_models = string_array(body, "loaded_models");
    let ram_models = string_array(body, "ram_models");

    match status.as_deref() {
        Some("loading") | Some("initializing") => return LlmHealthVerdict::Loading,
        Some("warmup") | Some("warming") => return LlmHealthVerdict::Warmup,
        Some("swapping") => return LlmHealthVerdict::Swapping,
        Some("ok") | Some("ready") if (200..300).contains(&code) => {
            return LlmHealthVerdict::Ready {
                max_context_tokens: max_ctx,
                loaded_models,
                ram_models,
            };
        }
        _ => {}
    }
    if (200..300).contains(&code) {
        LlmHealthVerdict::Ready {
            max_context_tokens: max_ctx,
            loaded_models,
            ram_models,
        }
    } else if code == 503 {
        LlmHealthVerdict::Loading
    } else {
        LlmHealthVerdict::Unhealthy(format!("HTTP {code} status={status:?}"))
    }
}

/// Pure parser for ORLM `GET /v1/models` into `(loaded_models, resident_models)`.
///
/// Matches real ORLM (`admin_handlers.zig`): `status == "gpu_resident"` is
/// GPU-loaded; `status == "ram_cached"` or `in_host_ram == true` is Host-RAM
/// resident. Legacy single-model entries lacking `status` default to GPU-loaded.
pub fn parse_models_response(body: &Value) -> (Vec<String>, Vec<String>) {
    let mut loaded = Vec::new();
    let mut resident = Vec::new();
    let mut seen_loaded = BTreeSet::new();
    let mut seen_resident = BTreeSet::new();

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
                .map(str::to_ascii_lowercase);
            let on_gpu_flag = item
                .get("loaded")
                .or_else(|| item.get("on_gpu"))
                .and_then(Value::as_bool);
            let in_ram_flag = item
                .get("in_host_ram")
                .or_else(|| item.get("resident"))
                .or_else(|| item.get("in_ram"))
                .and_then(Value::as_bool);

            let is_gpu_loaded = match on_gpu_flag {
                Some(b) => b,
                None => match state.as_deref() {
                    Some("gpu_resident" | "loaded" | "ready" | "active") | None => true,
                    Some("ram_cached" | "resident" | "ram" | "unloaded" | "evicted") => false,
                    Some(_) => false,
                },
            };
            let is_resident = is_gpu_loaded
                || in_ram_flag == Some(true)
                || matches!(state.as_deref(), Some("ram_cached" | "resident" | "ram"));

            if is_gpu_loaded && seen_loaded.insert(id.to_string()) {
                loaded.push(id.to_string());
            }
            if is_resident && seen_resident.insert(id.to_string()) {
                resident.push(id.to_string());
            }
        }
    }
    if loaded.is_empty() {
        for id in string_array(body, "loaded_models") {
            if seen_loaded.insert(id.clone()) {
                loaded.push(id);
            }
        }
    }
    if resident.is_empty() {
        for id in string_array(body, "resident_models")
            .into_iter()
            .chain(string_array(body, "ram_models"))
        {
            if seen_resident.insert(id.clone()) {
                resident.push(id);
            }
        }
    }
    (loaded, resident)
}

async fn scrape_metrics(client: &HttpJson) -> Option<LlmMetrics> {
    let (code, bytes) = client.request("GET", "/metrics", None).await.ok()?;
    if !(200..300).contains(&code) {
        return None;
    }
    let text = String::from_utf8_lossy(&bytes);
    Some(parse_orlm_metrics(&text))
}

/// Probe `http://127.0.0.1:<port>/health` (and `/v1/models` + `/metrics` once ready/swapping).
pub async fn probe_local_orlm(port: u16, timeout: Duration) -> LlmProbeSnapshot {
    let Ok(client) = HttpJson::parse_url(&format!("http://127.0.0.1:{port}")) else {
        return LlmProbeSnapshot {
            verdict: LlmHealthVerdict::Unhealthy("invalid probe URL".into()),
            loaded_models: Vec::new(),
            resident_models: Vec::new(),
            metrics: None,
        };
    };
    let client = client.with_read_timeout(timeout);
    let verdict = match client.get_json("/health").await {
        Ok((code, body)) => parse_health_response(code, &body),
        Err(e) => LlmHealthVerdict::Unhealthy(e.to_string()),
    };
    match &verdict {
        LlmHealthVerdict::Ready {
            max_context_tokens,
            loaded_models: health_loaded,
            ram_models: health_ram,
        } => {
            let (mut loaded_models, mut resident_models) = match client.get_json("/v1/models").await
            {
                Ok((code, body)) if (200..300).contains(&code) => parse_models_response(&body),
                _ => (Vec::new(), Vec::new()),
            };
            if loaded_models.is_empty() && !health_loaded.is_empty() {
                loaded_models = health_loaded.clone();
            }
            if resident_models.is_empty() && (!health_loaded.is_empty() || !health_ram.is_empty()) {
                let mut merged = health_loaded.clone();
                for r in health_ram {
                    if !merged.contains(r) {
                        merged.push(r.clone());
                    }
                }
                resident_models = merged;
            }
            let scraped = scrape_metrics(&client).await;
            let metrics = merge_metrics(scraped, *max_context_tokens);
            LlmProbeSnapshot {
                verdict,
                loaded_models,
                resident_models,
                metrics,
            }
        }
        LlmHealthVerdict::Swapping => {
            let (loaded_models, resident_models) = match client.get_json("/v1/models").await {
                Ok((code, body)) if (200..300).contains(&code) => parse_models_response(&body),
                _ => (Vec::new(), Vec::new()),
            };
            let metrics = merge_metrics(scrape_metrics(&client).await, None);
            LlmProbeSnapshot {
                verdict,
                loaded_models,
                resident_models,
                metrics,
            }
        }
        _ => LlmProbeSnapshot {
            verdict,
            loaded_models: Vec::new(),
            resident_models: Vec::new(),
            metrics: None,
        },
    }
}

/// Lightweight scrape of `orlm_requests_inflight` used during `Terminating` drain.
pub async fn probe_inflight_requests(port: u16, timeout: Duration) -> Option<u64> {
    let client = HttpJson::parse_url(&format!("http://127.0.0.1:{port}"))
        .ok()?
        .with_read_timeout(timeout);
    scrape_metrics(&client).await?.requests_inflight
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn health_and_models_parsers_cover_all_orlm_states() {
        assert_eq!(
            parse_health_response(
                200,
                &json!({
                    "status": "ok",
                    "max_context_tokens": 312000,
                    "loaded_models": ["qwen4"],
                    "ram_models": ["coder"]
                })
            ),
            LlmHealthVerdict::Ready {
                max_context_tokens: Some(312_000),
                loaded_models: vec!["qwen4".into()],
                ram_models: vec!["coder".into()],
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

        // Real ORLM 9190961c `/v1/models` shape: `status: "gpu_resident"` vs `"ram_cached"` + `in_host_ram`.
        let (loaded, resident) = parse_models_response(&json!({
            "object": "list",
            "data": [
                {"id": "qwen4", "status": "gpu_resident", "in_host_ram": true},
                {"id": "coder", "status": "ram_cached", "in_host_ram": true}
            ]
        }));
        assert_eq!(loaded, vec!["qwen4"]);
        assert_eq!(resident, vec!["qwen4", "coder"]);

        // Legacy real node03:9001 single-model `/v1/models` shape (no `status` field).
        let (legacy_loaded, legacy_res) = parse_models_response(&json!({
            "object": "list",
            "data": [
                {"id": "Qwen4-35B-A3B-FP8", "object": "model", "owned_by": "orlm", "max_model_len": 312000}
            ]
        }));
        assert_eq!(legacy_loaded, vec!["Qwen4-35B-A3B-FP8"]);
        assert_eq!(legacy_res, vec!["Qwen4-35B-A3B-FP8"]);
    }
}
