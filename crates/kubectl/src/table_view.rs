//! Kind-aware kubectl table renderers for standard Kubernetes resources
//! (Core v1, Apps v1, Networking v1) and custom `init-pro.io/v1` / Argo CRDs.
#![forbid(unsafe_code)]

use serde_json::Value;

use crate::verbs::age_between;

/// Render a formatted kubectl table tailored to `plural`, supporting both
/// `-A`/`--all-namespaces` (`NAMESPACE` first column) and `-o wide`.
pub(crate) fn render_resource_table(
    plural: &str,
    items: &[Value],
    all_namespaces: bool,
    wide: bool,
    now_secs: i64,
) -> String {
    if plural == "llms" && !all_namespaces {
        return crate::llm_view::render_llm_table(items);
    }
    match plural {
        "pods" => render_pods(items, all_namespaces, wide, now_secs),
        "nodes" => render_nodes(items, wide, now_secs),
        "deployments" => render_deployments(items, all_namespaces, now_secs),
        "services" => render_services(items, all_namespaces, now_secs),
        "ingresses" => render_ingresses(items, all_namespaces, now_secs),
        "namespaces" => render_namespaces(items, now_secs),
        "configmaps" => render_configmaps(items, all_namespaces, now_secs),
        "secrets" => render_secrets(items, all_namespaces, now_secs),
        _ => render_generic(items, all_namespaces, now_secs),
    }
}

fn render_pods(items: &[Value], all_ns: bool, wide: bool, now: i64) -> String {
    let mut header = base_header(all_ns, &["NAME", "READY", "STATUS", "RESTARTS", "AGE"]);
    if wide {
        header.extend(["IP".into(), "NODE".into()]);
    }
    let mut rows = vec![header];
    for v in items {
        let total = v["spec"]["containers"].as_array().map_or(0, Vec::len);
        let statuses = v["status"]["containerStatuses"].as_array();
        let ready = statuses.map_or(0, |a| {
            a.iter()
                .filter(|c| c["ready"].as_bool().unwrap_or(false))
                .count()
        });
        let restarts: u64 = statuses.map_or(0, |a| {
            a.iter()
                .map(|c| c["restartCount"].as_u64().unwrap_or(0))
                .sum()
        });
        let phase = if v["metadata"]["deletionTimestamp"].as_str().is_some() {
            "Terminating"
        } else {
            v["status"]["phase"].as_str().unwrap_or("Unknown")
        };
        let mut r = base_row(
            v,
            all_ns,
            vec![
                name_of(v),
                format!("{ready}/{total}"),
                phase.to_string(),
                restarts.to_string(),
                age_of(v, now),
            ],
        );
        if wide {
            r.push(str_or(&v["status"]["podIP"], "<none>"));
            r.push(str_or(&v["spec"]["nodeName"], "<none>"));
        }
        rows.push(r);
    }
    format_grid(&rows)
}

fn render_nodes(items: &[Value], wide: bool, now: i64) -> String {
    let mut header: Vec<String> = ["NAME", "STATUS", "ROLES", "AGE", "VERSION"]
        .into_iter()
        .map(str::to_string)
        .collect();
    if wide {
        header.push("INTERNAL-IP".into());
    }
    let mut rows = vec![header];
    for v in items {
        let ready = v["status"]["conditions"]
            .as_array()
            .and_then(|c| c.iter().find(|x| x["type"].as_str() == Some("Ready")))
            .and_then(|x| x["status"].as_str());
        let status = match ready {
            Some("True") => "Ready",
            Some("False") => "NotReady",
            _ => "Unknown",
        };
        let roles = extract_node_roles(v);
        let ver = str_or(&v["status"]["nodeInfo"]["kubeletVersion"], "<none>");
        let mut r = vec![name_of(v), status.into(), roles, age_of(v, now), ver];
        if wide {
            let ip = v["status"]["addresses"]
                .as_array()
                .and_then(|a| a.iter().find(|x| x["type"].as_str() == Some("InternalIP")))
                .and_then(|x| x["address"].as_str())
                .unwrap_or("<none>");
            r.push(ip.into());
        }
        rows.push(r);
    }
    format_grid(&rows)
}

fn extract_node_roles(v: &Value) -> String {
    let mut roles: Vec<String> = v["metadata"]["labels"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(k, _)| {
            k.strip_prefix("node-role.kubernetes.io/")
                .filter(|r| !r.is_empty())
                .map(str::to_string)
        })
        .collect();
    roles.sort();
    if roles.is_empty() {
        "<none>".into()
    } else {
        roles.join(",")
    }
}

fn render_deployments(items: &[Value], all_ns: bool, now: i64) -> String {
    let mut rows = vec![base_header(
        all_ns,
        &["NAME", "READY", "UP-TO-DATE", "AVAILABLE", "AGE"],
    )];
    for v in items {
        let desired = v["spec"]["replicas"].as_u64().unwrap_or(1);
        let ready = v["status"]["readyReplicas"].as_u64().unwrap_or(0);
        let updated = v["status"]["updatedReplicas"].as_u64().unwrap_or(0);
        let avail = v["status"]["availableReplicas"].as_u64().unwrap_or(0);
        rows.push(base_row(
            v,
            all_ns,
            vec![
                name_of(v),
                format!("{ready}/{desired}"),
                updated.to_string(),
                avail.to_string(),
                age_of(v, now),
            ],
        ));
    }
    format_grid(&rows)
}

fn render_services(items: &[Value], all_ns: bool, now: i64) -> String {
    let mut rows = vec![base_header(
        all_ns,
        &["NAME", "TYPE", "CLUSTER-IP", "PORT(S)", "AGE"],
    )];
    for v in items {
        let svc_type = str_or(&v["spec"]["type"], "ClusterIP");
        let cip = str_or(&v["spec"]["clusterIP"], "<none>");
        let ports = format_service_ports(v);
        rows.push(base_row(
            v,
            all_ns,
            vec![name_of(v), svc_type, cip, ports, age_of(v, now)],
        ));
    }
    format_grid(&rows)
}

fn format_service_ports(v: &Value) -> String {
    let Some(ports) = v["spec"]["ports"].as_array() else {
        return "<none>".into();
    };
    let parts: Vec<String> = ports
        .iter()
        .filter_map(|p| {
            let port = p["port"].as_u64()?;
            let proto = p["protocol"].as_str().unwrap_or("TCP");
            if let Some(np) = p["nodePort"].as_u64() {
                Some(format!("{port}:{np}/{proto}"))
            } else {
                Some(format!("{port}/{proto}"))
            }
        })
        .collect();
    if parts.is_empty() {
        "<none>".into()
    } else {
        parts.join(",")
    }
}

fn render_ingresses(items: &[Value], all_ns: bool, now: i64) -> String {
    let mut rows = vec![base_header(all_ns, &["NAME", "CLASS", "HOSTS", "AGE"])];
    for v in items {
        let class = str_or(&v["spec"]["ingressClassName"], "<none>");
        let hosts: Vec<&str> = v["spec"]["rules"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|r| r["host"].as_str())
            .collect();
        let hosts_str = if hosts.is_empty() {
            "*".into()
        } else {
            hosts.join(",")
        };
        rows.push(base_row(
            v,
            all_ns,
            vec![name_of(v), class, hosts_str, age_of(v, now)],
        ));
    }
    format_grid(&rows)
}

fn render_namespaces(items: &[Value], now: i64) -> String {
    let mut rows = vec![vec!["NAME".into(), "STATUS".into(), "AGE".into()]];
    for v in items {
        let status = str_or(&v["status"]["phase"], "Active");
        rows.push(vec![name_of(v), status, age_of(v, now)]);
    }
    format_grid(&rows)
}

fn render_configmaps(items: &[Value], all_ns: bool, now: i64) -> String {
    let mut rows = vec![base_header(all_ns, &["NAME", "DATA", "AGE"])];
    for v in items {
        let count = v["data"].as_object().map_or(0, |m| m.len())
            + v["binaryData"].as_object().map_or(0, |m| m.len());
        rows.push(base_row(
            v,
            all_ns,
            vec![name_of(v), count.to_string(), age_of(v, now)],
        ));
    }
    format_grid(&rows)
}

fn render_secrets(items: &[Value], all_ns: bool, now: i64) -> String {
    let mut rows = vec![base_header(all_ns, &["NAME", "TYPE", "DATA", "AGE"])];
    for v in items {
        let stype = str_or(&v["type"], "Opaque");
        let count = v["data"].as_object().map_or(0, |m| m.len());
        rows.push(base_row(
            v,
            all_ns,
            vec![name_of(v), stype, count.to_string(), age_of(v, now)],
        ));
    }
    format_grid(&rows)
}

fn render_generic(items: &[Value], all_ns: bool, now: i64) -> String {
    let mut rows = vec![base_header(all_ns, &["NAME", "PHASE", "AGE"])];
    for v in items {
        rows.push(base_row(
            v,
            all_ns,
            vec![
                name_of(v),
                str_or(&v["status"]["phase"], "Unknown"),
                age_of(v, now),
            ],
        ));
    }
    format_grid(&rows)
}

fn base_header(all_ns: bool, cols: &[&str]) -> Vec<String> {
    let mut out = Vec::with_capacity(cols.len() + usize::from(all_ns));
    if all_ns {
        out.push("NAMESPACE".into());
    }
    out.extend(cols.iter().map(|c| (*c).to_string()));
    out
}

fn base_row(v: &Value, all_ns: bool, rest: Vec<String>) -> Vec<String> {
    if !all_ns {
        return rest;
    }
    let mut out = Vec::with_capacity(rest.len() + 1);
    out.push(str_or(&v["metadata"]["namespace"], "default"));
    out.extend(rest);
    out
}

fn name_of(v: &Value) -> String {
    str_or(&v["metadata"]["name"], "<unknown>")
}

fn age_of(v: &Value, now: i64) -> String {
    age_between(v["metadata"]["creationTimestamp"].as_str(), now)
}

fn str_or(v: &Value, fallback: &str) -> String {
    v.as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback)
        .to_string()
}

fn format_grid(rows: &[Vec<String>]) -> String {
    let ncols = rows.first().map_or(0, Vec::len);
    let widths: Vec<usize> = (0..ncols)
        .map(|c| rows.iter().map(|r| r[c].len()).max().unwrap_or(0))
        .collect();
    rows.iter()
        .map(|r| {
            let mut line = String::new();
            for (i, cell) in r.iter().enumerate() {
                if i > 0 {
                    line.push_str("   ");
                }
                if i + 1 < ncols {
                    use std::fmt::Write as _;
                    let _ = write!(line, "{cell:<w$}", w = widths[i]);
                } else {
                    line.push_str(cell);
                }
            }
            line.trim_end().to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn renders_pods_wide_and_all_namespaces() {
        let pod = json!({
            "metadata": {"name": "api-0", "namespace": "prod", "creationTimestamp": "2026-12-27T00:00:00Z"},
            "spec": {"nodeName": "node03", "containers": [{"name": "a"}]},
            "status": {"phase": "Running", "podIP": "10.42.0.5", "containerStatuses": [{"ready": true, "restartCount": 2}]}
        });
        let table = render_resource_table("pods", &[pod], true, true, 1798329660);
        assert!(table.contains("NAMESPACE"));
        assert!(table.contains("prod"));
        assert!(table.contains("api-0"));
        assert!(table.contains("1/1"));
        assert!(table.contains("Running"));
        assert!(table.contains("10.42.0.5"));
        assert!(table.contains("node03"));
    }

    #[test]
    fn renders_nodes_and_services() {
        let node = json!({
            "metadata": {"name": "node03", "labels": {"node-role.kubernetes.io/control-plane": ""}},
            "status": {
                "conditions": [{"type": "Ready", "status": "True"}],
                "nodeInfo": {"kubeletVersion": "v1.32.0"},
                "addresses": [{"type": "InternalIP", "address": "192.0.2.10"}]
            }
        });
        let ntable = render_resource_table("nodes", &[node], false, true, 1798329660);
        assert!(
            ntable.contains("node03")
                && ntable.contains("Ready")
                && ntable.contains("control-plane")
                && ntable.contains("192.0.2.10")
        );

        let svc = json!({
            "metadata": {"name": "web"},
            "spec": {"type": "NodePort", "clusterIP": "10.43.0.10", "ports": [{"port": 80, "nodePort": 30080, "protocol": "TCP"}]}
        });
        let stable = render_resource_table("services", &[svc], false, false, 1798329660);
        assert!(
            stable.contains("NodePort")
                && stable.contains("10.43.0.10")
                && stable.contains("80:30080/TCP")
        );
    }
}
