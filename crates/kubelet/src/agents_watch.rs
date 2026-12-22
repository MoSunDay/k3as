//! Watch loop for node-side `Agent` execution (split from [`super`] to stay
//! well under the file-size cap and to wire event-driven `Notify` wakeups).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Instant;

use serde_json::Value;
use tokio::sync::Notify;

use crate::agent_objects as objs;
use crate::http::HttpJson;
use crate::watch_backoff::{log_watch_pause, watch_pause};

use super::{cancel_slot, AgentRecord, Desired, Killers, AGENTS_PATH};

/// Task 1: LIST + watch the agent collection (client-side nodeName filter).
/// D (K10): the re-LIST pause backs off along the shared curve
/// ([`watch_pause`]: 500 ms doubling to 5 min, reset by a cycle that ran
/// over a minute) instead of a flat 500 ms -- an apiserver that is down
/// costs one request per pause, not two per second.
///
/// Signals `wake` on every actionable LIST/WATCH delta so `run_task_with_wake`
/// reacts immediately instead of waiting out the 500 ms `RUN_PERIOD` poll.
pub(super) async fn watch_task(
    client: Arc<HttpJson>,
    node_name: String,
    desired: Desired,
    killers: Killers,
    wake: Arc<Notify>,
    shutdown: infra::Shutdown,
) {
    let mut failures = 0u32;
    loop {
        if shutdown.is_triggered() {
            return;
        }
        let started = Instant::now();
        let ended = match watch_cycle_with_wake(
            &client,
            &node_name,
            &desired,
            &killers,
            Some(&wake),
            &shutdown,
        )
        .await
        {
            Ok(()) => None,
            Err(_) if shutdown.is_triggered() => return,
            Err(e) => Some(e),
        };
        let (streak, pause) = watch_pause(failures, started.elapsed());
        failures = streak;
        if let Some(e) = ended {
            log_watch_pause("agent runner: watch", &e, failures, pause);
        }
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tokio::time::sleep(pause) => {}
        }
    }
}

#[cfg(test)]
pub(super) async fn watch_cycle(
    client: &HttpJson,
    node_name: &str,
    desired: &Desired,
    killers: &Killers,
    shutdown: &infra::Shutdown,
) -> Result<(), String> {
    watch_cycle_with_wake(client, node_name, desired, killers, None, shutdown).await
}

pub(super) async fn watch_cycle_with_wake(
    client: &HttpJson,
    node_name: &str,
    desired: &Desired,
    killers: &Killers,
    wake: Option<&Notify>,
    shutdown: &infra::Shutdown,
) -> Result<(), String> {
    let (code, list) = client
        .get_json(AGENTS_PATH)
        .await
        .map_err(|e| e.to_string())?;
    if code != 200 {
        return Err(format!("agent LIST returned {code}"));
    }
    let mut map = BTreeMap::new();
    for item in list
        .pointer("/items")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if objs::agent_node(item).as_deref() != Some(node_name) {
            continue;
        }
        if let Some(view) = objs::agent_view(item) {
            let key = view.key.clone();
            map.insert(
                key,
                AgentRecord {
                    view,
                    raw: item.clone(),
                },
            );
        }
    }
    // A DELETE missed during a watch gap still kills an in-flight execution.
    let live: BTreeSet<String> = map.keys().cloned().collect();
    let stale: Vec<String> = killers
        .lock()
        .await
        .keys()
        .filter(|k| !live.contains(*k))
        .cloned()
        .collect();
    for key in stale {
        cancel_slot(killers, &key, None, false).await;
    }
    // A same-name object re-created under another uid is "live", so the
    // stale sweep above keeps its key -- signal the OLD instance's attempt
    // explicitly (Q37 review). Its slot stays leased until its teardown
    // is over, and only then does the new instance's attempt start (the
    // no-overlap lease, `agents_slot.rs`).
    for (key, record) in &map {
        // L4: the relisted body is the reset's own write only when it says
        // so (`Pending`/`Restarted`); a Running record leaves the marker.
        let reset_echo = objs::is_reset_echo(&record.raw);
        cancel_slot(killers, key, Some(&record.view.uid), reset_echo).await;
    }
    let has_items = !map.is_empty();
    *desired.lock().await = map;
    if has_items {
        if let Some(w) = wake {
            w.notify_one();
        }
    }
    let rv = list
        .pointer("/metadata/resourceVersion")
        .and_then(Value::as_str)
        .unwrap_or("0");
    let mut conn = client
        .watch(&format!("{AGENTS_PATH}?watch=1&resourceVersion={rv}"))
        .await
        .map_err(|e| e.to_string())?;
    loop {
        let line = tokio::select! {
            _ = shutdown.cancelled() => return Err("shutdown".into()),
            line = conn.next_line() => line,
        };
        let Some(line) = line else {
            return Err("watch stream ended".into());
        };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(ev) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let typ = ev.pointer("/type").and_then(Value::as_str).unwrap_or("");
        let obj = ev.pointer("/object").cloned().unwrap_or(Value::Null);
        let Some(key) = objs::agent_key(&obj) else {
            continue;
        };
        // DELETED is node-independent (a delete must never be swallowed by
        // the binding filter): forget the desired entry and kill the
        // attempt NOW (Q37; the relist path above stays the backstop).
        if typ == "DELETED" {
            desired.lock().await.remove(&key);
            cancel_slot(killers, &key, None, false).await;
            if let Some(w) = wake {
                w.notify_one();
            }
            continue;
        }
        // Bound elsewhere / unbound by a MODIFIED (or ADDED for another
        // node): this event must not ENTER the desired map (Q37: an
        // unfiltered insert let a foreign node execute a bound agent in
        // the e2e). When the entry was OURS, the stale desired record is
        // dropped and its attempt cancelled at once instead of waiting
        // for the next relist (Q37 review; the relist path above stays
        // the backstop). NOTE: this check runs BEFORE the insert, never
        // after an early `continue` -- otherwise the unbind is never seen.
        if objs::agent_node(&obj).as_deref() != Some(node_name) {
            let was_ours = desired.lock().await.remove(&key).is_some();
            if was_ours {
                tracing::debug!(agent = %key, "agent unbound from this node: cancelling the attempt");
                cancel_slot(killers, &key, None, false).await;
                if let Some(w) = wake {
                    w.notify_one();
                }
            }
            continue;
        }
        if let Some(view) = objs::agent_view(&obj) {
            let actionable = !objs::is_terminal_phase(&view.phase);
            // Re-create delivered as MODIFIED (DELETE missed): only the OLD
            // instance's slot is cancelled; the new record replaces it.
            // L4: the same instance's echo clears a reset marker only when
            // it IS the reset's own `Pending`/`Restarted` write.
            cancel_slot(killers, &key, Some(&view.uid), objs::is_reset_echo(&obj)).await;
            desired
                .lock()
                .await
                .insert(key, AgentRecord { view, raw: obj });
            if actionable {
                if let Some(w) = wake {
                    w.notify_one();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_exec::Written;
    use crate::agents::{run_task_with_wake, AgentRunnerConfig, RUN_PERIOD};
    use serde_json::json;
    use std::path::PathBuf;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::Mutex;

    /// Proves that `run_task_with_wake` reacts to `wake.notify_one()` in
    /// milliseconds instead of sleeping for the full 500 ms `RUN_PERIOD`.
    #[tokio::test]
    async fn agent_run_task_wakes_immediately_on_notify() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hit = Arc::new(Notify::new());
        let hit_srv = hit.clone();
        let srv = tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                hit_srv.notify_one();
                let body = r#"{"apiVersion":"init-pro.io/v1","kind":"Agent","metadata":{"name":"a1","namespace":"default","uid":"u1","resourceVersion":"2"}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let client = Arc::new(HttpJson::parse_url(&format!("http://{addr}")).unwrap());
        let cfg = Arc::new(AgentRunnerConfig {
            server_url: format!("http://{addr}"),
            node_name: "node-a".into(),
            data_dir: PathBuf::from("/tmp/k3as-agent-wake-test"),
            runner_bin: None,
            hardened_runner_bin: None,
            exec_timeout: Duration::from_secs(10),
            server_token: None,
            anyhome_addr: None,
            sandbox: None,
            sandbox_io_wait: Duration::from_secs(1),
        });
        let desired: Desired = Arc::new(Mutex::new(BTreeMap::new()));
        let killers: Killers = Arc::new(Mutex::new(BTreeMap::new()));
        let written: Written = Arc::new(Mutex::new(BTreeMap::new()));
        let wake = Arc::new(Notify::new());
        let shutdown = infra::Shutdown::new();

        let task = tokio::spawn(run_task_with_wake(
            client,
            cfg,
            desired.clone(),
            killers,
            written,
            wake.clone(),
            shutdown.clone(),
        ));

        // Let run_task_with_wake enter its select! sleep(500ms) first.
        tokio::time::sleep(Duration::from_millis(20)).await;

        let raw = json!({
            "apiVersion": "init-pro.io/v1",
            "kind": "Agent",
            "metadata": { "name": "a1", "namespace": "default", "uid": "u1", "resourceVersion": "1" },
            "spec": { "nodeName": "node-a", "prompt": "hi" },
            "status": { "phase": "Pending" }
        });
        let view = objs::agent_view(&raw).unwrap();
        desired
            .lock()
            .await
            .insert(view.key.clone(), AgentRecord { view, raw });

        let t0 = Instant::now();
        wake.notify_one();
        tokio::time::timeout(Duration::from_millis(200), hit.notified())
            .await
            .expect("run_task_with_wake must wake before 200ms (RUN_PERIOD is 500ms)");
        let elapsed = t0.elapsed();
        assert!(
            elapsed < RUN_PERIOD / 2,
            "expected immediate notify wake, took {elapsed:?} vs RUN_PERIOD={RUN_PERIOD:?}"
        );

        shutdown.trigger();
        let _ = task.await;
        let _ = srv.await;
    }
}
