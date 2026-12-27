//! Streaming `kubectl wait --for=condition=...|--for=delete` (`11-3`).
//!
//! Uses [`crate::http_watch::WatchStream`] for millisecond-level condition &
//! deletion wakeup (`>= 50x` faster than 1s polling loops).
#![forbid(unsafe_code)]

use std::process::ExitCode;
use std::time::Duration;

use serde_json::Value;
use tokio::time::Instant;

use crate::http::HttpClient;
use crate::http_watch::{WatchItem, WatchOpen, WatchOpenError};
use crate::resources::{build_resource_path, ResourceSpec};
use crate::watch_cmd::build_watch_path;

/// Parsed `--for=` target for `kubectl wait`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WaitTarget {
    Delete,
    Condition { cond_type: String, status: String },
}

/// Parse `--for=delete` or `--for=condition=<Type>[=<Status>]`.
pub(crate) fn parse_wait_for(raw: &str) -> Result<WaitTarget, String> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("delete") {
        return Ok(WaitTarget::Delete);
    }
    let Some(rest) = trimmed
        .strip_prefix("condition=")
        .or_else(|| trimmed.strip_prefix("Condition="))
    else {
        return Err(format!(
            "unsupported --for={raw:?}: expected \"delete\" or \"condition=<Type>[=True|False]\""
        ));
    };
    let (cond_type, status) = match rest.split_once('=') {
        Some((t, s)) => (t.trim(), s.trim()),
        None => (rest.trim(), "True"),
    };
    if cond_type.is_empty() || status.is_empty() {
        return Err(format!(
            "invalid --for={raw:?}: empty condition type or status"
        ));
    }
    Ok(WaitTarget::Condition {
        cond_type: cond_type.to_string(),
        status: status.to_string(),
    })
}

/// True when `obj.status.conditions[]` carries a condition matching `cond_type` & `want_status`.
pub(crate) fn object_matches_condition(obj: &Value, cond_type: &str, want_status: &str) -> bool {
    let Some(conds) = obj.pointer("/status/conditions").and_then(Value::as_array) else {
        return false;
    };
    conds.iter().any(|c| {
        c.get("type")
            .and_then(Value::as_str)
            .is_some_and(|t| t.eq_ignore_ascii_case(cond_type))
            && c.get("status")
                .and_then(Value::as_str)
                .is_some_and(|s| s.eq_ignore_ascii_case(want_status))
    })
}

/// Streaming `kubectl wait <TYPE/NAME | TYPE NAME> --for=condition=...|--for=delete`.
pub(crate) async fn wait_for(
    http: &HttpClient,
    ns: &str,
    spec: ResourceSpec,
    name: &str,
    target: &WaitTarget,
    timeout: Option<Duration>,
) -> Result<String, String> {
    let deadline = timeout.map(|d| Instant::now() + d);
    let item_path = build_resource_path(spec, Some(ns), Some(name), None);
    let timeout_err = || {
        format!(
            "timed out waiting for the condition on {}/{name}",
            spec.plural
        )
    };

    loop {
        let (code, body) = http.get_json(&item_path).await?;
        match (code, target) {
            (404, WaitTarget::Delete) => {
                return Ok(format!("{}/{name} condition met", spec.plural));
            }
            (404, WaitTarget::Condition { .. }) => {
                return Err(format!(
                    "Error from server (NotFound): {}/{name} not found",
                    spec.plural
                ));
            }
            (200..=299, WaitTarget::Condition { cond_type, status })
                if object_matches_condition(&body, cond_type, status) =>
            {
                return Ok(format!("{}/{name} condition met", spec.plural));
            }
            (200..=299, _) => {}
            (c, _) => return Err(format!("wait get failed: HTTP {c} {body}")),
        }

        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(timeout_err());
        }
        let rv = body
            .pointer("/metadata/resourceVersion")
            .and_then(Value::as_str)
            .map(str::to_string);
        let watch_path =
            build_watch_path(spec, Some(ns), Some(name), None, rv.as_deref(), deadline);
        match http.open_watch(&watch_path, deadline).await {
            Ok(WatchOpen::Stream(mut stream)) => loop {
                match stream.next_item(deadline).await {
                    Ok(WatchItem::Event { event_type, object }) => {
                        if object.pointer("/metadata/name").and_then(Value::as_str) != Some(name) {
                            continue;
                        }
                        match target {
                            WaitTarget::Delete if event_type == "DELETED" => {
                                return Ok(format!("{}/{name} condition met", spec.plural));
                            }
                            WaitTarget::Condition { cond_type, status } => {
                                if event_type == "DELETED" {
                                    return Err(format!(
                                        "{}/{name} was deleted while waiting for condition={cond_type}",
                                        spec.plural
                                    ));
                                }
                                if object_matches_condition(&object, cond_type, status) {
                                    return Ok(format!("{}/{name} condition met", spec.plural));
                                }
                            }
                            _ => {}
                        }
                    }
                    Ok(WatchItem::TimedOut) => return Err(timeout_err()),
                    Ok(WatchItem::Eof | WatchItem::NonWatch) => break,
                    Err(e) => {
                        if deadline.is_some_and(|d| Instant::now() >= d) {
                            return Err(timeout_err());
                        }
                        return Err(e);
                    }
                }
            },
            Ok(WatchOpen::Status(410, _)) => continue,
            Ok(WatchOpen::Status(c, val)) => return Err(format!("watch failed: HTTP {c} {val}")),
            Err(WatchOpenError::TimedOut) => return Err(timeout_err()),
            Err(WatchOpenError::Transport(e)) => {
                if deadline.is_some_and(|d| Instant::now() >= d) {
                    return Err(timeout_err());
                }
                return Err(e);
            }
        }
    }
}

/// Entrypoint for `kubectl wait <TYPE/NAME | TYPE NAME> --for=... [--timeout=30s] [-n ns]`.
pub(crate) fn run_wait(args: &[String]) -> ExitCode {
    let mut server = crate::default_server();
    let mut server_explicit = crate::default_server_is_explicit();
    let mut namespace = crate::DEFAULT_NAMESPACE.to_string();
    let mut kubeconfig: Option<String> = None;
    let mut for_raw: Option<String> = None;
    let mut timeout = Some(Duration::from_secs(30));
    let mut positional: Vec<String> = Vec::new();

    let mut idx = 1usize;
    while idx < args.len() {
        let arg = args[idx].as_str();
        let (name, inline) = match arg.split_once('=') {
            Some((n, v)) => (n, Some(v)),
            None => (arg, None),
        };
        if !matches!(
            name,
            "--server" | "--kubeconfig" | "--namespace" | "-n" | "--for" | "--timeout"
        ) {
            if name.starts_with('-') && name.len() > 1 {
                eprintln!("error: unknown flag: {name}");
                return ExitCode::from(1);
            }
            positional.push(arg.to_string());
            idx += 1;
            continue;
        }
        let val = match inline {
            Some(v) => v.to_string(),
            None => {
                idx += 1;
                match args.get(idx) {
                    Some(v) => v.clone(),
                    None => {
                        eprintln!("error: flag needs an argument: {name}");
                        return ExitCode::from(1);
                    }
                }
            }
        };
        match name {
            "--server" => {
                server = val;
                server_explicit = true;
            }
            "--kubeconfig" => kubeconfig = Some(val),
            "--namespace" | "-n" => namespace = val,
            "--for" => for_raw = Some(val),
            "--timeout" => match crate::parse_timeout(&val) {
                Ok(d) => timeout = Some(d),
                Err(e) => {
                    eprintln!("error: {e}");
                    return ExitCode::from(1);
                }
            },
            _ => {}
        }
        idx += 1;
    }

    let Some(for_str) = for_raw else {
        eprintln!("error: --for is required (e.g. --for=condition=Ready or --for=delete)");
        return ExitCode::from(1);
    };
    let target = match parse_wait_for(&for_str) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(1);
        }
    };
    let (spec, res_name) = match crate::resolve_positionals(&positional, true) {
        Ok((s, Some(n))) => (s, n),
        Ok((_, None)) => {
            eprintln!("error: resource must be specified as TYPE/NAME or TYPE NAME");
            return ExitCode::from(1);
        }
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(1);
        }
    };
    let http = match crate::connect_transport_with(&server, server_explicit, kubeconfig.as_deref())
    {
        Ok(h) => h,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(1);
        }
    };
    let rt = match crate::runtime() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(1);
        }
    };
    match rt.block_on(wait_for(
        &http, &namespace, spec, &res_name, &target, timeout,
    )) {
        Ok(msg) => {
            println!("{msg}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
#[path = "watch_cmd_tests.rs"]
mod tests;
