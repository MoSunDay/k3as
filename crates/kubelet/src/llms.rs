//! Node-side `init-pro.io/v1 Llm` control loop + `SlotGuard` anti-overlap
//! state machine (TODO **04-2**), symmetrical to [`crate::agents`].
//!
//! Two tasks spawned by [`spawn_llm_runner`]:
//! 1. `llm_watch_task`: LIST + WATCH `/apis/init-pro.io/v1/llms` with
//!    client-side `spec.nodeName` filtering (G52) and exponential reconnect
//!    backoff ([`crate::watch_backoff`]). Maintains `desired` and signals
//!    [`cancel_slot`] when an `Llm` is deleted, unbound, enters a recreate
//!    `teardown_hold`, or changes `uid` / runtime spec fingerprint.
//! 2. `llm_run_task`: waits for initial LIST sync, sweeps orphan `orlm` PIDs +
//!    stale `OwnerKind::Llm` ledger leases once at startup, then scans
//!    `desired` periodically, acquiring [`SlotGuard`] per `Llm` key so no two
//!    attempts for the same key can EVER overlap on VRAM.
#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use tokio::sync::{watch, Mutex, Notify};
use tokio::task::JoinHandle;

use crate::agents::{cancel_slot, Killers, SlotGuard};
use crate::gpu::lease::OwnerKind;
use crate::gpu::{self, GpuHandle};
use crate::http::HttpJson;
use crate::llms_exec::{run_llm_attempt, AttemptOutcome, LlmRunnerConfig};
use crate::llms_metrics::LlmHotSwapDesired;
use crate::llms_spec::{is_bound_to_node, parse_llm_record, sweep_orphan_llm_pids, LlmRecord};
use crate::watch_backoff::{log_watch_pause, watch_pause};

const LLMS_PATH: &str = "/apis/init-pro.io/v1/llms";
const RUN_PERIOD: Duration = Duration::from_millis(250);

type DesiredMap = Arc<Mutex<BTreeMap<String, LlmRecord>>>;

/// Tracks the running spec fingerprint per key so spec edits trigger cancel +
/// sequential restart without overlapping GPU leases.
type ActiveFingerprints = Arc<Mutex<BTreeMap<String, (String, String)>>>;
type HotSwapSenders = Arc<Mutex<BTreeMap<String, watch::Sender<LlmHotSwapDesired>>>>;

async fn notify_hotswap(senders: &HotSwapSenders, key: &str, desired: &LlmHotSwapDesired) {
    if let Some(tx) = senders.lock().await.get(key) {
        tx.send_if_modified(|cur| {
            if cur != desired {
                *cur = desired.clone();
                true
            } else {
                false
            }
        });
    }
}

/// Per-key exponential failure backoff state.
#[derive(Clone, Debug)]
struct BackoffState {
    failures: u32,
    next_try: Instant,
}

type BackoffMap = Arc<Mutex<BTreeMap<String, BackoffState>>>;

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Pure exponential retry delay: `base * 2^(failures-1)` capped at `max_delay`.
pub fn retry_backoff_delay(failures: u32, base: Duration, max_delay: Duration) -> Duration {
    let shift = failures.saturating_sub(1).min(10);
    let mul = 1u32 << shift;
    base.saturating_mul(mul).min(max_delay)
}

/// Spawn the two node-side `Llm` loops (watch + run), sharing `gpu` with the
/// kubelet pod/node loops so Pod and Llm GPU allocations never race.
pub fn spawn_llm_runner(
    cfg: LlmRunnerConfig,
    gpu: GpuHandle,
    shutdown: infra::Shutdown,
) -> Vec<JoinHandle<()>> {
    let client = match HttpJson::parse_for_agent(
        &cfg.server_url,
        Some(&cfg.data_dir),
        cfg.server_ca_pem.clone(),
    ) {
        Ok(c) => Arc::new(c.with_token(cfg.server_token.clone())),
        Err(e) => {
            tracing::error!(
                target: "init-pro",
                error = %e,
                "kubelet::llms: bad server URL; llm runner not starting"
            );
            return Vec::new();
        }
    };
    let desired: DesiredMap = Arc::new(Mutex::new(BTreeMap::new()));
    let synced = Arc::new(AtomicBool::new(false));
    let killers: Killers = Arc::new(Mutex::new(BTreeMap::new()));
    let active_fps: ActiveFingerprints = Arc::new(Mutex::new(BTreeMap::new()));
    let hotswap_senders: HotSwapSenders = Arc::new(Mutex::new(BTreeMap::new()));
    let backoffs: BackoffMap = Arc::new(Mutex::new(BTreeMap::new()));
    let wake = Arc::new(Notify::new());

    tracing::info!(
        target: "init-pro",
        node = %cfg.node_name,
        server = %cfg.server_url,
        "kubelet::llms loops starting (TODO 04-2)"
    );
    vec![
        tokio::spawn(llm_watch_task(
            client.clone(),
            cfg.node_name.clone(),
            desired.clone(),
            synced.clone(),
            killers.clone(),
            active_fps.clone(),
            hotswap_senders.clone(),
            wake.clone(),
            shutdown.clone(),
        )),
        tokio::spawn(llm_run_task(
            client,
            cfg,
            gpu,
            desired,
            synced,
            killers,
            active_fps,
            hotswap_senders,
            backoffs,
            wake,
            shutdown,
        )),
    ]
}

#[allow(clippy::too_many_arguments)]
async fn llm_watch_task(
    client: Arc<HttpJson>,
    node_name: String,
    desired: DesiredMap,
    synced: Arc<AtomicBool>,
    killers: Killers,
    active_fps: ActiveFingerprints,
    hotswap_senders: HotSwapSenders,
    wake: Arc<Notify>,
    shutdown: infra::Shutdown,
) {
    let mut attempt: u32 = 0;
    loop {
        if shutdown.is_triggered() {
            return;
        }
        let cycle_start = Instant::now();
        let rv = match list_llms(
            &client,
            &node_name,
            &desired,
            &killers,
            &active_fps,
            &hotswap_senders,
        )
        .await
        {
            Ok(rv) => {
                synced.store(true, Ordering::Release);
                wake.notify_one();
                attempt = 0;
                rv
            }
            Err(e) => {
                let (next, pause) = watch_pause(attempt, cycle_start.elapsed());
                attempt = next;
                log_watch_pause("llm-list", &e, attempt, pause);
                tokio::select! {
                    _ = shutdown.cancelled() => return,
                    _ = tokio::time::sleep(pause) => continue,
                }
            }
        };

        let watch_path = if rv.is_empty() {
            format!("{LLMS_PATH}?watch=1")
        } else {
            format!("{LLMS_PATH}?watch=1&resourceVersion={rv}")
        };
        let mut conn = match client.watch(&watch_path).await {
            Ok(c) => c,
            Err(e) => {
                let (next, pause) = watch_pause(attempt, cycle_start.elapsed());
                attempt = next;
                log_watch_pause("llm-watch-connect", &e.to_string(), attempt, pause);
                tokio::select! {
                    _ = shutdown.cancelled() => return,
                    _ = tokio::time::sleep(pause) => continue,
                }
            }
        };

        loop {
            let line = tokio::select! {
                _ = shutdown.cancelled() => return,
                l = conn.next_line() => l,
            };
            let Some(line) = line else {
                break; // stream closed -> reconnect with fresh LIST
            };
            if line.trim().is_empty() {
                continue;
            }
            let Ok(ev) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if apply_watch_event(
                &ev,
                &node_name,
                &desired,
                &killers,
                &active_fps,
                &hotswap_senders,
            )
            .await
            {
                wake.notify_one();
            }
        }
    }
}

async fn list_llms(
    client: &HttpJson,
    node_name: &str,
    desired: &DesiredMap,
    killers: &Killers,
    active_fps: &ActiveFingerprints,
    hotswap_senders: &HotSwapSenders,
) -> Result<String, String> {
    let (code, body) = client
        .get_json(LLMS_PATH)
        .await
        .map_err(|e| format!("GET {LLMS_PATH}: {e}"))?;
    if !(200..300).contains(&code) {
        return Err(format!("GET {LLMS_PATH}: HTTP {code} {body}"));
    }
    let rv = body
        .pointer("/metadata/resourceVersion")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mut next_map: BTreeMap<String, LlmRecord> = BTreeMap::new();
    if let Some(items) = body.get("items").and_then(Value::as_array) {
        for obj in items {
            if let Some(rec) = parse_llm_record(obj) {
                if is_bound_to_node(&rec, node_name) {
                    next_map.insert(rec.key.clone(), rec);
                }
            }
        }
    }
    let to_cancel = diff_cancellations(&next_map, active_fps).await;
    let hotswaps: Vec<(String, LlmHotSwapDesired)> = next_map
        .iter()
        .filter(|(k, r)| !r.deleting && !r.teardown_hold_active && !to_cancel.contains(*k))
        .map(|(k, r)| (k.clone(), r.hotswap.clone()))
        .collect();
    {
        let mut d = desired.lock().await;
        *d = next_map;
    }
    for key in to_cancel {
        cancel_slot(killers, &key, None, false).await;
    }
    for (key, hs) in hotswaps {
        notify_hotswap(hotswap_senders, &key, &hs).await;
    }
    Ok(rv)
}

async fn apply_watch_event(
    ev: &Value,
    node_name: &str,
    desired: &DesiredMap,
    killers: &Killers,
    active_fps: &ActiveFingerprints,
    hotswap_senders: &HotSwapSenders,
) -> bool {
    let ty = ev.get("type").and_then(Value::as_str).unwrap_or("");
    let Some(obj) = ev.get("object") else {
        return false;
    };
    let Some(rec) = parse_llm_record(obj) else {
        return false;
    };
    let key = rec.key.clone();
    let should_keep = ty != "DELETED" && is_bound_to_node(&rec, node_name);
    let mut live_hotswap: Option<LlmHotSwapDesired> = None;
    let (cancel, changed) = if !should_keep {
        let removed = desired.lock().await.remove(&key).is_some();
        (true, removed)
    } else {
        let needs_stop = rec.deleting || rec.teardown_hold_active || {
            let active = active_fps.lock().await;
            active
                .get(&key)
                .map(|(uid, fp)| uid != &rec.uid || fp != &rec.spec_fingerprint)
                .unwrap_or(false)
        };
        if !needs_stop {
            live_hotswap = Some(rec.hotswap.clone());
        }
        desired.lock().await.insert(key.clone(), rec);
        (needs_stop, true)
    };
    if cancel {
        cancel_slot(killers, &key, None, false).await;
    } else if let Some(hs) = live_hotswap {
        notify_hotswap(hotswap_senders, &key, &hs).await;
    }
    changed
}

async fn diff_cancellations(
    next_map: &BTreeMap<String, LlmRecord>,
    active_fps: &ActiveFingerprints,
) -> Vec<String> {
    let active = active_fps.lock().await;
    let mut cancel = Vec::new();
    for (key, (uid, fp)) in active.iter() {
        let keep = next_map
            .get(key)
            .map(|r| {
                !r.deleting && !r.teardown_hold_active && &r.uid == uid && &r.spec_fingerprint == fp
            })
            .unwrap_or(false);
        if !keep {
            cancel.push(key.clone());
        }
    }
    cancel
}

#[allow(clippy::too_many_arguments)]
async fn llm_run_task(
    client: Arc<HttpJson>,
    cfg: LlmRunnerConfig,
    gpu: GpuHandle,
    desired: DesiredMap,
    synced: Arc<AtomicBool>,
    killers: Killers,
    active_fps: ActiveFingerprints,
    hotswap_senders: HotSwapSenders,
    backoffs: BackoffMap,
    wake: Arc<Notify>,
    shutdown: infra::Shutdown,
) {
    let mut orphan_swept = false;
    let mut tick = tokio::time::interval(RUN_PERIOD);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => {
                let keys: Vec<String> = active_fps.lock().await.keys().cloned().collect();
                for k in keys {
                    cancel_slot(&killers, &k, None, false).await;
                }
                let deadline = Instant::now() + cfg.drain_timeout + cfg.stop_grace + Duration::from_secs(2);
                while !killers.lock().await.is_empty() && Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                return;
            }
            _ = tick.tick() => {}
            _ = wake.notified() => {}
        }
        if !synced.load(Ordering::Acquire) {
            continue;
        }
        let snapshot: Vec<LlmRecord> = desired.lock().await.values().cloned().collect();
        if !orphan_swept {
            orphan_swept = true;
            let live_uids: BTreeSet<String> = snapshot.iter().map(|r| r.uid.clone()).collect();
            let swept = sweep_orphan_llm_pids(&cfg.data_dir, &live_uids);
            if !swept.is_empty() {
                tracing::info!(target: "init-pro", pids = ?swept, "kubelet::llms: signaled orphan orlm processes");
            }
            if let Some(backend) = &cfg.backend {
                let cleaned =
                    crate::llms_engine::sweep_orphan_llm_sandboxes(backend, &live_uids).await;
                if cleaned > 0 {
                    tracing::info!(target: "init-pro", cleaned, "kubelet::llms: cleaned orphan clone3 Llm sandboxes");
                }
            }
            let mut g = gpu::lock(&gpu);
            if g.ledger
                .reconcile_kind(OwnerKind::Llm, &live_uids, now_unix())
            {
                let _ = g.ledger.save();
            }
        }
        {
            let live_keys: BTreeSet<&str> = snapshot.iter().map(|r| r.key.as_str()).collect();
            backoffs
                .lock()
                .await
                .retain(|k, _| live_keys.contains(k.as_str()));
        }
        for rec in snapshot {
            if rec.deleting || rec.teardown_hold_active {
                cancel_slot(&killers, &rec.key, None, false).await;
                continue;
            }
            // Check backoff gate before acquiring a slot.
            if let Some(b) = backoffs.lock().await.get(&rec.key) {
                if Instant::now() < b.next_try {
                    continue;
                }
            }
            // SlotGuard::acquire structurally refuses an occupied key -> ZERO overlap!
            let Some((guard, cancel_rx)) =
                SlotGuard::acquire(Arc::clone(&killers), &rec.key, &rec.uid).await
            else {
                notify_hotswap(&hotswap_senders, &rec.key, &rec.hotswap).await;
                continue;
            };
            active_fps.lock().await.insert(
                rec.key.clone(),
                (rec.uid.clone(), rec.spec_fingerprint.clone()),
            );
            let (hs_tx, hs_rx) = watch::channel(rec.hotswap.clone());
            hotswap_senders.lock().await.insert(rec.key.clone(), hs_tx);

            let c = client.clone();
            let cfg_c = cfg.clone();
            let gpu_c = gpu.clone();
            let fps_c = active_fps.clone();
            let hs_c = hotswap_senders.clone();
            let bo_c = backoffs.clone();
            let wake_c = wake.clone();
            tokio::spawn(async move {
                let outcome = run_llm_attempt(&cfg_c, &c, &gpu_c, &rec, cancel_rx, hs_rx).await;
                fps_c.lock().await.remove(&rec.key);
                hs_c.lock().await.remove(&rec.key);
                match outcome {
                    AttemptOutcome::StoppedCleanly => {
                        bo_c.lock().await.remove(&rec.key);
                    }
                    AttemptOutcome::Backoff => {
                        let mut map = bo_c.lock().await;
                        let failures = map.get(&rec.key).map(|b| b.failures + 1).unwrap_or(1);
                        let delay = retry_backoff_delay(
                            failures,
                            cfg_c.retry_base_delay,
                            cfg_c.retry_max_delay,
                        );
                        map.insert(
                            rec.key.clone(),
                            BackoffState {
                                failures,
                                next_try: Instant::now() + delay,
                            },
                        );
                    }
                }
                // Guard drops LAST — strictly AFTER child exit + GPU release.
                drop(guard);
                // Wake llm_run_task immediately so a queued recreate/spec-edit
                // acquires the freed slot without sleeping out RUN_PERIOD (250 ms).
                wake_c.notify_one();
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Proves that `apply_watch_event` ignores foreign-node events (returning
    /// `false` so no spurious wake occurs) and returns `true` for bound-node
    /// additions and removals.
    #[tokio::test]
    async fn llm_watch_event_wakes_only_on_bound_node_changes() {
        let desired: DesiredMap = Arc::new(Mutex::new(BTreeMap::new()));
        let killers: Killers = Arc::new(Mutex::new(BTreeMap::new()));
        let active_fps: ActiveFingerprints = Arc::new(Mutex::new(BTreeMap::new()));
        let hotswap_senders: HotSwapSenders = Arc::new(Mutex::new(BTreeMap::new()));

        let foreign = json!({
            "type": "ADDED",
            "object": {
                "apiVersion": "init-pro.io/v1",
                "kind": "Llm",
                "metadata": { "name": "m1", "namespace": "default", "uid": "u1" },
                "spec": { "nodeName": "node-b", "model": "qwen" }
            }
        });
        assert!(
            !apply_watch_event(
                &foreign,
                "node-a",
                &desired,
                &killers,
                &active_fps,
                &hotswap_senders,
            )
            .await
        );

        let local = json!({
            "type": "ADDED",
            "object": {
                "apiVersion": "init-pro.io/v1",
                "kind": "Llm",
                "metadata": { "name": "m2", "namespace": "default", "uid": "u2" },
                "spec": { "nodeName": "node-a", "model": "qwen" }
            }
        });
        assert!(
            apply_watch_event(
                &local,
                "node-a",
                &desired,
                &killers,
                &active_fps,
                &hotswap_senders,
            )
            .await
        );
        assert!(desired.lock().await.contains_key("default/m2"));

        let del = json!({
            "type": "DELETED",
            "object": {
                "apiVersion": "init-pro.io/v1",
                "kind": "Llm",
                "metadata": { "name": "m2", "namespace": "default", "uid": "u2" },
                "spec": { "nodeName": "node-a", "model": "qwen" }
            }
        });
        assert!(
            apply_watch_event(
                &del,
                "node-a",
                &desired,
                &killers,
                &active_fps,
                &hotswap_senders,
            )
            .await
        );
        assert!(desired.lock().await.is_empty());
    }
}
