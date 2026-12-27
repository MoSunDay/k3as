//! `kubectl describe (TYPE/NAME | TYPE NAME)` (TODO **03-2**).
//!
//! Renders structured human-readable descriptions for `init-pro.io/v1 Llm`
//! (with GPU topology, model list, runtime flags, router exposure, metrics,
//! and conditions) plus a clean generic view for other supported kinds.
#![forbid(unsafe_code)]

use std::fmt::Write as _;

use serde_json::Value;

use crate::http::HttpClient;
use crate::verbs::resource_path;

/// Fetch a single object and format it in kubectl `describe` style.
pub(crate) async fn describe(
    http: &HttpClient,
    ns: &str,
    api_version: &str,
    plural: &str,
    name: &str,
) -> Result<String, String> {
    let (code, body) = http
        .get_json(&resource_path(api_version, plural, ns, Some(name)))
        .await?;
    if code == 404 {
        return Err(format!("{plural}/{name} not found"));
    }
    if !(200..300).contains(&code) {
        return Err(format!("describe failed: HTTP {code} {body}"));
    }
    Ok(render_describe(&body))
}

/// Pure renderer for `kubectl describe`.
pub(crate) fn render_describe(item: &Value) -> String {
    if item["kind"].as_str() == Some("Llm") {
        render_describe_llm(item)
    } else if let Some(core) = crate::describe_core::render_core_describe(item) {
        core
    } else {
        render_describe_generic(item)
    }
}

fn render_describe_llm(item: &Value) -> String {
    let mut out = String::new();
    let meta = &item["metadata"];
    let spec = &item["spec"];
    let status = &item["status"];

    let _ = writeln!(out, "Name:         {}", str_or(&meta["name"], "<unknown>"));
    let _ = writeln!(
        out,
        "Namespace:    {}",
        str_or(&meta["namespace"], "default")
    );
    let _ = writeln!(
        out,
        "API Version:  {}",
        str_or(&item["apiVersion"], "init-pro.io/v1")
    );
    let _ = writeln!(out, "Kind:         Llm");
    let _ = writeln!(out, "Engine:       {}", str_or(&spec["engine"], "orlm"));
    let _ = writeln!(out, "Phase:        {}", str_or(&status["phase"], "Pending"));
    let node = status["nodeName"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| spec["nodeName"].as_str().filter(|s| !s.is_empty()))
        .unwrap_or("<none>");
    let _ = writeln!(out, "Node:         {node}");
    let _ = writeln!(
        out,
        "Endpoint:     {}",
        str_or(&status["endpoint"], "<none>")
    );

    let gpus = &spec["gpu"];
    let _ = writeln!(out, "GPU:");
    let _ = writeln!(
        out,
        "  Resource:       {}",
        str_or(&gpus["resource"], "nvidia.com/gpu")
    );
    let _ = writeln!(
        out,
        "  Count:          {}",
        gpus["count"].as_u64().unwrap_or(1)
    );
    if let Some(arch) = gpus["computeArch"].as_str() {
        let _ = writeln!(out, "  Compute Arch:   {arch}");
    }
    if let Some(vram) = gpus["minVramMiB"].as_u64() {
        let _ = writeln!(out, "  Min VRAM (MiB): {vram}");
    }
    if let Some(product) = gpus["product"].as_str() {
        let _ = writeln!(out, "  Product:        {product}");
    }
    if let Some(alloc) = status["allocatedGpus"].as_array() {
        if !alloc.is_empty() {
            let joined: Vec<String> = alloc
                .iter()
                .filter_map(|v| v.as_u64().map(|n| n.to_string()))
                .collect();
            let _ = writeln!(out, "  Allocated:      [{}]", joined.join(", "));
        }
    }

    let _ = writeln!(out, "Models:");
    if let Some(models) = spec["models"].as_array() {
        for m in models {
            let alias = str_or(&m["alias"], "?");
            let path = str_or(&m["path"], "?");
            let def = if m["default"].as_bool() == Some(true) {
                " (default)"
            } else {
                ""
            };
            let prec = m["precision"].as_str().unwrap_or("auto");
            let mtp = m["mtpDraft"]
                .as_u64()
                .map(|n| format!(", mtp={n}"))
                .unwrap_or_default();
            let part = m["gpuPartition"]
                .as_str()
                .map(|p| format!(", gpus={p}"))
                .unwrap_or_default();
            let _ = writeln!(
                out,
                "  - {alias}{def}: {path} [precision={prec}{part}{mtp}]"
            );
        }
    }

    let rt = &spec["runtime"];
    if rt.is_object() {
        let _ = writeln!(out, "Runtime:");
        if let Some(b) = rt["maxBatch"].as_u64() {
            let _ = writeln!(out, "  Max Batch:      {b}");
        }
        if let Some(gb) = rt["hostRamGb"].as_u64() {
            let _ = writeln!(out, "  Host RAM (GB):  {gb}");
        }
        if let Some(ctx) = rt["maxContexts"].as_u64() {
            let _ = writeln!(out, "  Max Contexts:   {ctx}");
        }
        let _ = writeln!(
            out,
            "  Flags:          adaptiveMtp={}, cudaGraph={}, lazyGpu={}, keepInRam={}, pinWeights={}",
            rt["adaptiveMtp"].as_bool().unwrap_or(false),
            rt["cudaGraph"].as_bool().unwrap_or(false),
            rt["lazyGpu"].as_bool().unwrap_or(false),
            rt["keepInRam"].as_bool().unwrap_or(false),
            rt["pinModelWeights"].as_bool().unwrap_or(false),
        );
    }

    let serve = &spec["serve"];
    if serve.is_object() {
        let _ = writeln!(out, "Serve:");
        if let Some(port) = serve["port"].as_u64() {
            let _ = writeln!(out, "  Port:           {port}");
        }
        let _ = writeln!(
            out,
            "  Router:         expose={}, host={}, prefix={}, cacheSaltAffinity={}",
            serve["exposeViaRouter"].as_bool().unwrap_or(false),
            str_or(&serve["routerHost"], "<default>"),
            str_or(&serve["routerPathPrefix"], "/v1"),
            serve["cacheSaltAffinity"].as_bool().unwrap_or(false),
        );
    }

    append_string_list(&mut out, "Loaded Models", &status["loadedModels"]);
    append_string_list(&mut out, "Resident Models", &status["residentModels"]);
    if let Some(m) = status["metrics"].as_object() {
        let _ = writeln!(out, "Metrics:");
        if let Some(v) = m.get("tokensPerSec").and_then(Value::as_f64) {
            let _ = writeln!(out, "  Decode Tok/s:   {v:.1}");
        }
        if let Some(v) = m
            .get("activeBatch")
            .or_else(|| m.get("requestsInflight"))
            .and_then(Value::as_u64)
        {
            let _ = writeln!(out, "  Active Batch:   {v}");
        }
        if let Some(v) = m.get("kvCacheUsagePct").and_then(Value::as_f64) {
            let _ = writeln!(out, "  KV Cache Usage: {v:.1}%");
        }
        if let Some(v) = m.get("cacheSaltHitRatioPct").and_then(Value::as_f64) {
            let _ = writeln!(out, "  Salt Cache Hit: {v:.1}%");
        }
        if let Some(v) = m.get("modelSwapsTotal").and_then(Value::as_u64) {
            let _ = writeln!(out, "  Model Swaps:    {v}");
        }
        if let Some(v) = m.get("maxContextTokens").and_then(Value::as_u64) {
            let _ = writeln!(out, "  Max Context:    {v}");
        }
    }

    if let Some(conds) = status["conditions"].as_array() {
        if !conds.is_empty() {
            let _ = writeln!(out, "Conditions:");
            for c in conds {
                let _ = writeln!(
                    out,
                    "  - {}: {} ({}) {}",
                    str_or(&c["type"], "?"),
                    str_or(&c["status"], "?"),
                    str_or(&c["reason"], "-"),
                    c["message"].as_str().unwrap_or(""),
                );
            }
        }
    }
    out
}

fn render_describe_generic(item: &Value) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Name:         {}",
        str_or(&item["metadata"]["name"], "<unknown>")
    );
    let _ = writeln!(
        out,
        "Namespace:    {}",
        str_or(&item["metadata"]["namespace"], "default")
    );
    let _ = writeln!(
        out,
        "API Version:  {}",
        str_or(&item["apiVersion"], "<unknown>")
    );
    let _ = writeln!(out, "Kind:         {}", str_or(&item["kind"], "<unknown>"));
    let _ = writeln!(
        out,
        "Phase:        {}",
        str_or(&item["status"]["phase"], "Unknown")
    );
    if let Ok(yaml) = serde_yaml_ng::to_string(item) {
        let _ = writeln!(out, "---");
        out.push_str(&yaml);
    }
    out
}

fn append_string_list(out: &mut String, label: &str, v: &Value) {
    if let Some(arr) = v.as_array() {
        let items: Vec<&str> = arr.iter().filter_map(Value::as_str).collect();
        if !items.is_empty() {
            let _ = writeln!(out, "{label}: {}", items.join(", "));
        }
    }
}

fn str_or(v: &Value, fallback: &str) -> String {
    v.as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback)
        .to_string()
}
