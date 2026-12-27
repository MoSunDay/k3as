//! Streaming `kubectl get -w/--watch` over [`crate::http_watch::WatchStream`] (`11-3`).
#![forbid(unsafe_code)]

use std::io::Write;
use std::time::Duration;

use serde_json::Value;
use tokio::time::Instant;

use crate::http::HttpClient;
use crate::http_watch::{WatchItem, WatchOpen, WatchOpenError};
use crate::resources::{build_resource_path, ResourceSpec};
use crate::verbs::{now_epoch, qualified_name, Output};

/// Build a `?watch=1` collection URL with optional `fieldSelector`, `resourceVersion`,
/// and remaining `timeoutSeconds`.
pub(crate) fn build_watch_path(
    spec: ResourceSpec,
    ns_opt: Option<&str>,
    name: Option<&str>,
    selector: Option<&str>,
    rv: Option<&str>,
    deadline: Option<Instant>,
) -> String {
    let mut path = build_resource_path(spec, ns_opt, None, selector);
    let mut sep = if path.contains('?') { '&' } else { '?' };
    path.push(sep);
    path.push_str("watch=1");
    sep = '&';
    if let Some(n) = name {
        path.push(sep);
        path.push_str("fieldSelector=metadata.name=");
        path.push_str(n);
    }
    if let Some(rv) = rv.filter(|s| !s.is_empty()) {
        path.push(sep);
        path.push_str("resourceVersion=");
        path.push_str(rv);
    }
    if let Some(d) = deadline {
        let rem = d
            .saturating_duration_since(Instant::now())
            .as_secs()
            .clamp(1, 300);
        path.push(sep);
        path.push_str(&format!("timeoutSeconds={rem}"));
    }
    path
}

fn format_watch_event_line(
    spec: ResourceSpec,
    event_type: &str,
    obj: &Value,
    all_namespaces: bool,
    output: Output,
) -> String {
    match output {
        Output::Json => format!(
            "{}\n",
            serde_json::json!({ "type": event_type, "object": obj })
        ),
        Output::Yaml => {
            let y = serde_yaml_ng::to_string(obj).unwrap_or_default();
            format!("---\n# event: {event_type}\n{y}")
        }
        Output::Name => format!("{event_type}\t{}\n", qualified_name(obj)),
        Output::Table | Output::Wide => {
            let rendered = crate::table_view::render_resource_table(
                spec.plural,
                std::slice::from_ref(obj),
                all_namespaces && spec.namespaced,
                matches!(output, Output::Wide),
                now_epoch(),
            );
            let row = rendered.lines().nth(1).unwrap_or("").trim_end();
            format!("{event_type:<8}  {row}\n")
        }
    }
}

/// Streaming `kubectl get <res> [name] -w/--watch`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn watch_get<W: Write>(
    http: &HttpClient,
    ns: &str,
    spec: ResourceSpec,
    name: Option<&str>,
    all_namespaces: bool,
    selector: Option<&str>,
    output: Output,
    timeout: Option<Duration>,
    out: &mut W,
) -> Result<(), String> {
    let deadline = timeout.map(|d| Instant::now() + d);
    let ns_opt = if all_namespaces && name.is_none() {
        None
    } else {
        Some(ns)
    };
    let init_path = build_resource_path(spec, ns_opt, name, selector);
    let (code, body) = http.get_json(&init_path).await?;
    if code == 404 {
        let what = name
            .map(|n| format!("{}/{n}", spec.plural))
            .unwrap_or_else(|| spec.plural.to_string());
        return Err(format!("{what} not found"));
    }
    if !(200..300).contains(&code) {
        return Err(format!("get failed: HTTP {code} {body}"));
    }

    let mut rv = body
        .pointer("/metadata/resourceVersion")
        .and_then(Value::as_str)
        .map(str::to_string);
    let items: Vec<Value> = if name.is_some() {
        vec![body.clone()]
    } else {
        body["items"].as_array().cloned().unwrap_or_default()
    };
    if !items.is_empty() {
        match output {
            Output::Table | Output::Wide => {
                let table = crate::table_view::render_resource_table(
                    spec.plural,
                    &items,
                    all_namespaces && spec.namespaced,
                    matches!(output, Output::Wide),
                    now_epoch(),
                );
                let _ = out.write_all(table.as_bytes());
            }
            _ => {
                for item in &items {
                    let line = format_watch_event_line(spec, "ADDED", item, all_namespaces, output);
                    let _ = out.write_all(line.as_bytes());
                }
            }
        }
        let _ = out.flush();
    }

    loop {
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Ok(());
        }
        let watch_path = build_watch_path(spec, ns_opt, name, selector, rv.as_deref(), deadline);
        match http.open_watch(&watch_path, deadline).await {
            Ok(WatchOpen::Stream(mut stream)) => loop {
                match stream.next_item(deadline).await {
                    Ok(WatchItem::Event { event_type, object }) => {
                        if let Some(want) = name {
                            if object.pointer("/metadata/name").and_then(Value::as_str)
                                != Some(want)
                            {
                                continue;
                            }
                        }
                        if let Some(next_rv) = object
                            .pointer("/metadata/resourceVersion")
                            .and_then(Value::as_str)
                        {
                            rv = Some(next_rv.to_string());
                        }
                        let line = format_watch_event_line(
                            spec,
                            &event_type,
                            &object,
                            all_namespaces,
                            output,
                        );
                        let _ = out.write_all(line.as_bytes());
                        let _ = out.flush();
                    }
                    Ok(WatchItem::TimedOut) => return Ok(()),
                    Ok(WatchItem::Eof | WatchItem::NonWatch) => break,
                    Err(e) => {
                        if deadline.is_some_and(|d| Instant::now() >= d) {
                            return Ok(());
                        }
                        return Err(e);
                    }
                }
            },
            Ok(WatchOpen::Status(410, _)) => rv = None,
            Ok(WatchOpen::Status(code, val)) => {
                return Err(format!("watch failed: HTTP {code} {val}"));
            }
            Err(WatchOpenError::TimedOut) => return Ok(()),
            Err(WatchOpenError::Transport(e)) => {
                if deadline.is_some_and(|d| Instant::now() >= d) {
                    return Ok(());
                }
                return Err(e);
            }
        }
    }
}
