//! Rich table renderer for `init-pro.io/v1` `Llm` objects (TODO **03-2**).
//!
//! Pure formatting helpers kept separate from `verbs.rs` to stay well under the
//! file-size cap and keep `Llm`-specific column projection cohesive.
#![forbid(unsafe_code)]

use serde_json::Value;

/// Render the `NAME   ENGINE   NODE   GPUS   MODELS   PHASE   ENDPOINT` table
/// for `kubectl get llm` (3-space column gaps, last column unpadded).
pub(crate) fn render_llm_table(items: &[Value]) -> String {
    let mut rows: Vec<[String; 7]> = vec![[
        "NAME".into(),
        "ENGINE".into(),
        "NODE".into(),
        "GPUS".into(),
        "MODELS".into(),
        "PHASE".into(),
        "ENDPOINT".into(),
    ]];
    for item in items {
        rows.push([
            str_or(&item["metadata"]["name"], "<unknown>"),
            str_or(&item["spec"]["engine"], "orlm"),
            llm_node_cell(item),
            llm_gpus_cell(item),
            llm_models_cell(item),
            str_or(&item["status"]["phase"], "Pending"),
            str_or(&item["status"]["endpoint"], "<none>"),
        ]);
    }
    format_aligned_table(&rows)
}

fn str_or(v: &Value, fallback: &str) -> String {
    v.as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback)
        .to_string()
}

fn llm_node_cell(item: &Value) -> String {
    item["status"]["nodeName"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| item["spec"]["nodeName"].as_str().filter(|s| !s.is_empty()))
        .unwrap_or("<none>")
        .to_string()
}

fn llm_gpus_cell(item: &Value) -> String {
    if let Some(arr) = item["status"]["allocatedGpus"].as_array() {
        if !arr.is_empty() {
            let idx: Vec<String> = arr
                .iter()
                .filter_map(|v| v.as_u64().map(|n| n.to_string()))
                .collect();
            if !idx.is_empty() {
                return format!("{}({})", idx.len(), idx.join(","));
            }
        }
    }
    if let Some(count) = item["spec"]["gpu"]["count"].as_u64() {
        return count.to_string();
    }
    if let Some(indices) = item["spec"]["gpu"]["deviceIndices"].as_array() {
        if !indices.is_empty() {
            return indices.len().to_string();
        }
    }
    "1".to_string()
}

fn llm_models_cell(item: &Value) -> String {
    if let Some(arr) = item["status"]["loadedModels"].as_array() {
        let names: Vec<&str> = arr.iter().filter_map(Value::as_str).collect();
        if !names.is_empty() {
            return names.join(",");
        }
    }
    if let Some(arr) = item["spec"]["models"].as_array() {
        let aliases: Vec<&str> = arr
            .iter()
            .filter_map(|m| m["alias"].as_str())
            .filter(|s| !s.is_empty())
            .collect();
        if !aliases.is_empty() {
            return aliases.join(",");
        }
    }
    "<none>".to_string()
}

fn format_aligned_table<const N: usize>(rows: &[[String; N]]) -> String {
    let mut widths = [0usize; N];
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.len());
        }
    }
    let mut out = String::new();
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            out.push_str(cell);
            if i + 1 < N {
                let pad = widths[i].saturating_sub(cell.len()) + 3;
                for _ in 0..pad {
                    out.push(' ');
                }
            }
        }
        out.push('\n');
    }
    out
}
