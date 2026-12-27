//! Structured `kubectl describe` renderers for standard Kubernetes resources
//! (`Node`, `Pod`, `Deployment`, `Service`, `ConfigMap`, `Secret`).
//!
//! Secret values are NEVER printed (only key names and byte sizes).
#![forbid(unsafe_code)]

use std::fmt::Write as _;

use serde_json::Value;

fn str_or<'a>(v: &'a Value, fallback: &'a str) -> &'a str {
    v.as_str().filter(|s| !s.is_empty()).unwrap_or(fallback)
}

fn write_kv_map(out: &mut String, title: &str, v: &Value) {
    let Some(map) = v.as_object() else {
        let _ = writeln!(out, "{title}:      <none>");
        return;
    };
    if map.is_empty() {
        let _ = writeln!(out, "{title}:      <none>");
        return;
    }
    let mut keys: Vec<&String> = map.keys().collect();
    keys.sort();
    for (idx, k) in keys.into_iter().enumerate() {
        let val = map[k].as_str().unwrap_or("");
        if idx == 0 {
            let _ = writeln!(out, "{title}:      {k}={val}");
        } else {
            let _ = writeln!(out, "              {k}={val}");
        }
    }
}

fn write_conditions(out: &mut String, conds: &Value) {
    let Some(arr) = conds.as_array() else {
        return;
    };
    if arr.is_empty() {
        return;
    }
    let _ = writeln!(out, "Conditions:");
    for c in arr {
        let _ = writeln!(
            out,
            "  - {}: {} ({}) {}",
            str_or(&c["type"], "?"),
            str_or(&c["status"], "?"),
            str_or(&c["reason"], "-"),
            c["message"].as_str().unwrap_or("")
        );
    }
}

pub(crate) fn render_core_describe(item: &Value) -> Option<String> {
    match item["kind"].as_str()? {
        "Node" => Some(render_node(item)),
        "Pod" => Some(render_pod(item)),
        "Deployment" => Some(render_deployment(item)),
        "Service" => Some(render_service(item)),
        "ConfigMap" => Some(render_configmap(item)),
        "Secret" => Some(render_secret(item)),
        _ => None,
    }
}

fn render_node(item: &Value) -> String {
    let mut out = String::new();
    let meta = &item["metadata"];
    let _ = writeln!(out, "Name:         {}", str_or(&meta["name"], "<unknown>"));
    write_kv_map(&mut out, "Labels", &meta["labels"]);
    write_kv_map(&mut out, "Annotations", &meta["annotations"]);
    if let Some(cidr) = item["spec"]["podCIDR"].as_str().filter(|s| !s.is_empty()) {
        let _ = writeln!(out, "PodCIDR:      {cidr}");
    }
    if let Some(addrs) = item["status"]["addresses"].as_array() {
        if !addrs.is_empty() {
            let _ = writeln!(out, "Addresses:");
            for a in addrs {
                let _ = writeln!(
                    out,
                    "  {}: {}",
                    str_or(&a["type"], "?"),
                    str_or(&a["address"], "-")
                );
            }
        }
    }
    write_conditions(&mut out, &item["status"]["conditions"]);
    out
}

fn render_pod(item: &Value) -> String {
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
    let _ = writeln!(out, "Node:         {}", str_or(&spec["nodeName"], "<none>"));
    let _ = writeln!(out, "Status:       {}", str_or(&status["phase"], "Pending"));
    let _ = writeln!(out, "IP:           {}", str_or(&status["podIP"], "<none>"));
    write_kv_map(&mut out, "Labels", &meta["labels"]);
    write_kv_map(&mut out, "Annotations", &meta["annotations"]);
    if let Some(cs) = spec["containers"].as_array() {
        let _ = writeln!(out, "Containers:");
        for c in cs {
            let _ = writeln!(
                out,
                "  {}: image={}",
                str_or(&c["name"], "?"),
                str_or(&c["image"], "-")
            );
        }
    }
    write_conditions(&mut out, &status["conditions"]);
    out
}

fn render_deployment(item: &Value) -> String {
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
    write_kv_map(&mut out, "Labels", &meta["labels"]);
    write_kv_map(&mut out, "Selector", &spec["selector"]["matchLabels"]);
    let desired = spec["replicas"].as_u64().unwrap_or(1);
    let updated = status["updatedReplicas"].as_u64().unwrap_or(0);
    let ready = status["readyReplicas"].as_u64().unwrap_or(0);
    let avail = status["availableReplicas"].as_u64().unwrap_or(0);
    let _ = writeln!(
        out,
        "Replicas:     {desired} desired | {updated} updated | {ready} ready | {avail} available"
    );
    let _ = writeln!(
        out,
        "StrategyType: {}",
        str_or(&spec["strategy"]["type"], "RollingUpdate")
    );
    write_conditions(&mut out, &status["conditions"]);
    out
}

fn render_service(item: &Value) -> String {
    let mut out = String::new();
    let meta = &item["metadata"];
    let spec = &item["spec"];
    let _ = writeln!(out, "Name:         {}", str_or(&meta["name"], "<unknown>"));
    let _ = writeln!(
        out,
        "Namespace:    {}",
        str_or(&meta["namespace"], "default")
    );
    write_kv_map(&mut out, "Labels", &meta["labels"]);
    write_kv_map(&mut out, "Selector", &spec["selector"]);
    let _ = writeln!(out, "Type:         {}", str_or(&spec["type"], "ClusterIP"));
    let _ = writeln!(
        out,
        "IP:           {}",
        str_or(&spec["clusterIP"], "<none>")
    );
    if let Some(ports) = spec["ports"].as_array() {
        for p in ports {
            let port = p["port"].as_u64().unwrap_or(0);
            let proto = str_or(&p["protocol"], "TCP");
            let np = p["nodePort"]
                .as_u64()
                .map(|n| format!(" (NodePort {n})"))
                .unwrap_or_default();
            let _ = writeln!(out, "Port:         {port}/{proto}{np}");
        }
    }
    out
}

fn render_configmap(item: &Value) -> String {
    let mut out = String::new();
    let meta = &item["metadata"];
    let _ = writeln!(out, "Name:         {}", str_or(&meta["name"], "<unknown>"));
    let _ = writeln!(
        out,
        "Namespace:    {}",
        str_or(&meta["namespace"], "default")
    );
    write_kv_map(&mut out, "Labels", &meta["labels"]);
    let _ = writeln!(out, "Data");
    let _ = writeln!(out, "====");
    if let Some(map) = item["data"].as_object() {
        let mut keys: Vec<&String> = map.keys().collect();
        keys.sort();
        for k in keys {
            let val = map[k].as_str().unwrap_or("");
            let _ = writeln!(out, "{k}:\n----\n{val}");
        }
    }
    out
}

fn render_secret(item: &Value) -> String {
    let mut out = String::new();
    let meta = &item["metadata"];
    let _ = writeln!(out, "Name:         {}", str_or(&meta["name"], "<unknown>"));
    let _ = writeln!(
        out,
        "Namespace:    {}",
        str_or(&meta["namespace"], "default")
    );
    write_kv_map(&mut out, "Labels", &meta["labels"]);
    let _ = writeln!(out, "Type:         {}", str_or(&item["type"], "Opaque"));
    let _ = writeln!(out, "Data");
    let _ = writeln!(out, "====");
    let mut sizes: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
    if let Some(map) = item["data"].as_object() {
        for (k, v) in map {
            let sz = v
                .as_str()
                .map(|s| common::b64::decode(s).map(|b| b.len()).unwrap_or(s.len()))
                .unwrap_or(0);
            sizes.insert(k.as_str(), sz);
        }
    }
    if let Some(map) = item["stringData"].as_object() {
        for (k, v) in map {
            let sz = v.as_str().map(str::len).unwrap_or(0);
            sizes.insert(k.as_str(), sz);
        }
    }
    for (k, sz) in sizes {
        let _ = writeln!(out, "{k}:  {sz} bytes");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn describes_node_and_redacts_secret_values() {
        let node = json!({
            "kind": "Node",
            "metadata": {
                "name": "agent-1",
                "annotations": { "init-pro.io/rdb-node-id": "2" }
            },
            "status": {
                "addresses": [{ "type": "InternalIP", "address": "127.0.0.1" }],
                "conditions": [{ "type": "Ready", "status": "True", "reason": "KubeletReady" }]
            }
        });
        let rendered = render_core_describe(&node).expect("node");
        assert!(rendered.contains("agent-1") && rendered.contains("init-pro.io/rdb-node-id=2"));
        assert!(!rendered.contains("Phase:        Unknown"));

        let secret = json!({
            "kind": "Secret",
            "metadata": { "name": "s1", "namespace": "default" },
            "type": "Opaque",
            "data": { "pass": "c2VjcmV0LXZhbHVl" }
        });
        let sec_out = render_core_describe(&secret).expect("secret");
        assert!(sec_out.contains("pass:  12 bytes"));
        assert!(!sec_out.contains("c2VjcmV0LXZhbHVl"));
    }
}
