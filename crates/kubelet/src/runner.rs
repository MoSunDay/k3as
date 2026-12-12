//! The kubelet loops (TODO **T4.2** + **T4.6**): five tasks spawned by
//! [`spawn`] — a pod watch (LIST + watch stream -> desired map), the sync
//! cycle (snapshot -> [`crate::sync::plan`] -> execute -> `/status`
//! writes), node registration + `kube-node-lease` heartbeat, since Scope C
//! (Q31) the local container log/exec HTTP listener
//! ([`crate::server::serve`]), and since T4.6 (Q39) the periodic
//! copytruncate log-rotation sweep
//! ([`crate::log_rotate::sweep`]). All errors are logged and retried;
//! nothing panics. Tracing target is `"init-pro"`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use crate::cri_backend::CriBackend;
use crate::env_fetch;
use crate::exec::{execute, snapshot};
use crate::http::HttpJson;
use crate::node::{node_task, now_str};
use crate::objects::{self, PodView};
use crate::probe_events::emit_invalid_probe_events;
use crate::probes::dispatch::{dispatchable, order_due, DueProbe, ProbeDispatcher, ProbeKey};
use crate::probes::{pod_identity, ready_sandbox, PodProbeState, ProbeKind};
use crate::status::{build_pod_status, merge_pod_for_status, status_semantically_eq};
use crate::sync::{self, Snapshot};
use crate::volumes;
use crate::watch_backoff::{log_watch_pause, watch_pause};

pub use crate::config::KubeletConfig;

/// Node name default: `$HOSTNAME`, else `hostname` output, else a constant.
pub fn default_node_name() -> String {
    if let Ok(h) = std::env::var("HOSTNAME") {
        let h = h.trim().to_string();
        if !h.is_empty() {
            return h;
        }
    }
    if let Ok(out) = std::process::Command::new("hostname").output() {
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !s.is_empty() {
                return s;
            }
        }
    }
    "init-pro-node".to_string()
}

/// Spawn the kubelet tasks; join handles drain on shutdown.
///
/// Five loops: pod watch, sync cycle, node/lease heartbeat, the local
/// log/exec HTTP listener ([`crate::server::serve`], Q31 — the apiserver
/// relay dials it on `cfg.node_ip:cfg.kubelet_port`), and the T4.6/Q39
/// log-rotation sweep over `cfg.log_root()`.
pub fn spawn(
    cfg: KubeletConfig,
    cri: Arc<dyn CriBackend>,
    shutdown: infra::Shutdown,
) -> Vec<JoinHandle<()>> {
    let client = match HttpJson::parse_for_agent(
        &cfg.server_url,
        Some(&cfg.data_dir),
        cfg.server_ca_pem.clone(),
    ) {
        Ok(c) => Arc::new(c.with_token(cfg.server_token.clone())),
        Err(e) => {
            tracing::error!(target: "init-pro", error = %e, "kubelet: bad server URL; not starting");
            return Vec::new();
        }
    };
    let desired: Arc<Mutex<BTreeMap<String, PodView>>> = Arc::new(Mutex::new(BTreeMap::new()));
    let desired_synced = Arc::new(AtomicBool::new(false));
    // T7.2 (Q61): the shared GPU plane (durable ledger + inventory cache)
    // behind a std Mutex — critical sections never span an await.
    let gpu: crate::gpu::GpuHandle = Arc::new(std::sync::Mutex::new(crate::gpu::GpuRuntime::open(
        &cfg.data_dir,
        cfg.gpu_inventory.clone(),
    )));
    tracing::info!(
        target: "init-pro",
        node = %cfg.node_name, server = %cfg.server_url,
        local = %format!("{}:{}", cfg.node_ip, cfg.kubelet_port),
        "kubelet loops starting (T4.2)"
    );
    vec![
        tokio::spawn(watch_task(
            client.clone(),
            cfg.node_name.clone(),
            desired.clone(),
            desired_synced.clone(),
            shutdown.clone(),
        )),
        tokio::spawn(sync_task(
            client.clone(),
            cri.clone(),
            cfg.clone(),
            desired,
            desired_synced,
            gpu.clone(),
            shutdown.clone(),
        )),
        tokio::spawn(node_task(client, cfg.clone(), gpu, shutdown.clone())),
        // Task 4 (T4.2 Scope C / Q31): plain-HTTP container logs + exec for
        // the apiserver relay. Same `CriCtl`-backed seam as the sync loop;
        // a bind failure must not take the whole kubelet down, so the error
        // is logged inside [`server_task`] instead of failing `spawn`.
        tokio::spawn(server_task(cfg.clone(), cri, shutdown.clone())),
        // Task 5 (T4.6/Q39): copytruncate rotation of oversized pod logs
        // (>= 100 MiB, 5 generations retained). Runs off the async runtime
        // via spawn_blocking — a 100 MiB copy must not stall the reactor.
        tokio::spawn(log_rotate_task(cfg, shutdown)),
    ]
}

/// Task 5: periodic [`crate::log_rotate::sweep`] under the kubelet log root,
/// plus -- since C4 -- the age-based retirement of per-date log dirs
/// ([`crate::log_retention::sweep`]). Individual file failures are logged
/// inside the sweeps and retried on the next tick; a join failure is logged
/// and the loop continues.
async fn log_rotate_task(cfg: KubeletConfig, shutdown: infra::Shutdown) {
    let policy = crate::log_rotate::LogRotatePolicy::default();
    let mut tick = tokio::time::interval(policy.scan_period);
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tick.tick() => {}
        }
        let root = cfg.log_root();
        let pass = tokio::task::spawn_blocking(move || {
            let rotated = crate::log_rotate::sweep(&root, &policy);
            // C4: date dirs older than the retention window (and idle) go.
            let now = SystemTime::now();
            let retired = crate::log_retention::sweep(&root, now, &crate::log_rotate::today(now));
            (rotated, retired)
        })
        .await;
        match pass {
            Ok((rotated, 0)) if rotated > 0 => {
                tracing::info!(target: "init-pro", rotated, "kubelet: log rotation pass (T4.6)");
            }
            Ok((rotated, retired)) if retired > 0 => {
                tracing::info!(
                    target: "init-pro",
                    rotated,
                    retired,
                    "kubelet: log rotation + stale-date-dir retirement pass (T4.6/C4)"
                );
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(target: "init-pro", error = %e, "kubelet: log rotation sweep join failed");
            }
        }
    }
}

/// Adapter around [`crate::server::serve`] so the join set stays
/// `JoinHandle<()>`: bind failures (bad node_ip / port already taken) are
/// logged and end this one task only.
async fn server_task(cfg: KubeletConfig, backend: Arc<dyn CriBackend>, shutdown: infra::Shutdown) {
    if let Err(e) = crate::server::serve(cfg, backend, shutdown).await {
        tracing::warn!(target: "init-pro", error = %e, "kubelet: local log/exec API exited");
    }
}

type Desired = Arc<Mutex<BTreeMap<String, PodView>>>;

/// Task 1: LIST + watch `/api/v1/pods`, keeping the desired map current.
/// D (K10): the re-LIST pause backs off along the shared curve
/// ([`watch_pause`]: 500 ms doubling to 5 min, reset by a cycle that ran
/// over a minute) instead of a flat 500 ms -- an apiserver that is down
/// costs one request per pause, not two per second.
async fn watch_task(
    client: Arc<HttpJson>,
    node_name: String,
    desired: Desired,
    synced: Arc<AtomicBool>,
    shutdown: infra::Shutdown,
) {
    let mut failures = 0u32;
    loop {
        if shutdown.is_triggered() {
            return;
        }
        let started = Instant::now();
        let ended = match watch_cycle(&client, &node_name, &desired, &synced, &shutdown).await {
            Ok(()) => None,
            Err(_) if shutdown.is_triggered() => return,
            Err(e) => Some(e),
        };
        let (streak, pause) = watch_pause(failures, started.elapsed());
        failures = streak;
        if let Some(e) = ended {
            log_watch_pause("kubelet: pod watch", &e, failures, pause);
        }
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tokio::time::sleep(pause) => {}
        }
    }
}

async fn watch_cycle(
    client: &HttpJson,
    node_name: &str,
    desired: &Desired,
    synced: &AtomicBool,
    shutdown: &infra::Shutdown,
) -> Result<(), String> {
    // Relist: replace the desired map wholesale, then follow live events.
    let (code, list) = client
        .get_json("/api/v1/pods")
        .await
        .map_err(|e| e.to_string())?;
    if code != 200 {
        return Err(format!("LIST pods -> HTTP {code}"));
    }
    let mut map = BTreeMap::new();
    for item in list
        .pointer("/items")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if objects::pod_node(item).as_deref() == Some(node_name) {
            if let Some(v) = objects::pod_view(item) {
                // Soft-deleted pods stay desired (deleted=true) so their
                // CRI state gets torn down; hard-deleted ones are absent.
                map.insert(v.key.clone(), v);
            }
        }
    }
    *desired.lock().await = map;
    synced.store(true, Ordering::Release);
    let rv = list
        .pointer("/metadata/resourceVersion")
        .and_then(Value::as_str)
        .unwrap_or("0");
    let mut conn = client
        .watch(&format!("/api/v1/pods?watch=1&resourceVersion={rv}"))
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
        let typ = ev
            .pointer("/type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let obj = ev.pointer("/object").cloned().unwrap_or(Value::Null);
        apply_event(&typ, &obj, node_name, &mut *desired.lock().await);
    }
}

/// Fold one watch event into the desired map (pure map mutation). A hard
/// DELETE leaves a `deleted=true` tombstone so the sync cycle can tear down
/// CRI state before pruning it; soft deletes arrive via `deletionTimestamp`.
fn apply_event(typ: &str, obj: &Value, node_name: &str, map: &mut BTreeMap<String, PodView>) {
    let Some(key) = objects::pod_key(obj) else {
        return;
    };
    let ours = objects::pod_node(obj).as_deref() == Some(node_name);
    if typ == "DELETED" {
        if !ours {
            map.remove(&key);
            return;
        }
        if let Some(mut view) = objects::pod_view(obj) {
            view.deleted = true;
            map.insert(key, view);
        }
        return;
    }
    if typ != "ADDED" && typ != "MODIFIED" {
        return;
    }
    let Some(view) = objects::pod_view(obj) else {
        return;
    };
    if ours {
        map.insert(key, view);
    } else {
        map.remove(&key);
    }
}

/// Task 2: every sync period — snapshot, plan, execute, report statuses.
async fn sync_task(
    client: Arc<HttpJson>,
    cri: Arc<dyn CriBackend>,
    cfg: KubeletConfig,
    desired: Desired,
    desired_synced: Arc<AtomicBool>,
    gpu: crate::gpu::GpuHandle,
    shutdown: infra::Shutdown,
) {
    let mut tick = tokio::time::interval(cfg.sync_period);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_status: BTreeMap<String, Value> = BTreeMap::new();
    // T4.7: dedup state for CreateContainerConfigError events —
    // "pod-key/container" -> last posted reason (one event per failure).
    let mut last_env_events: BTreeMap<String, String> = BTreeMap::new();
    // T4.14 (Q55): dedup state for host-mounts + action-error events.
    let mut last_host_events: BTreeMap<String, String> = BTreeMap::new();
    let mut last_action_events: BTreeMap<String, String> = BTreeMap::new();
    // G62: dedup state for ProbeInvalid events (one per bad declaration).
    let mut last_probe_events: BTreeMap<String, String> = BTreeMap::new();
    let mut probes = PodProbeState::new();
    // Second-round review: probes dispatch concurrently; the dispatcher
    // outlives every pass so a result slower than one cycle has a home.
    // Its wait is bounded by the sync period: a slow probe never costs the
    // loop more than one extra period.
    let mut dispatcher = ProbeDispatcher::with_budget(cfg.sync_period);
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => {
                // T4.1 follow-up (Sprint 28): tear every sandbox down before
                // this task exits, so the agent can stop containerd without
                // orphaning shims. Bounded; the supervisor fires only after
                // the caller joins THIS task, so the order is structural.
                let n = crate::sync::drain_sandboxes(
                    cri.as_ref(),
                    crate::sync::SANDBOX_DRAIN_BUDGET,
                )
                .await;
                tracing::info!(
                    target: "init-pro",
                    node = %cfg.node_name,
                    sandboxes = n,
                    "kubelet drained (sandbox teardown done)"
                );
                return;
            }
            _ = tick.tick() => {}
        }
        if !desired_synced.load(Ordering::Acquire) {
            continue;
        }
        // C2: a cycle may be parked on a slow apiserver/CRI/registry call,
        // and the caller's shutdown join must not wait for it -- race the
        // cycle against the token, then fall through to the teardown arm
        // above (which re-checks `cancelled`, so it always runs).
        tokio::select! {
            _ = shutdown.cancelled() => {
                tracing::warn!(
                    target: "init-pro",
                    node = %cfg.node_name,
                    "kubelet: sync cycle abandoned on shutdown"
                );
            }
            _ = sync_once(
                &client,
                cri.as_ref(),
                &cfg,
                &desired,
                &gpu,
                &mut probes,
                &mut dispatcher,
                &mut last_status,
                &mut last_env_events,
                &mut last_host_events,
                &mut last_action_events,
                &mut last_probe_events,
            ) => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn sync_once(
    client: &HttpJson,
    cri: &dyn CriBackend,
    cfg: &KubeletConfig,
    desired: &Desired,
    gpu: &crate::gpu::GpuHandle,
    probes: &mut PodProbeState,
    dispatcher: &mut ProbeDispatcher,
    last_status: &mut BTreeMap<String, Value>,
    last_env_events: &mut BTreeMap<String, String>,
    last_host_events: &mut BTreeMap<String, String>,
    last_action_events: &mut BTreeMap<String, String>,
    last_probe_events: &mut BTreeMap<String, String>,
) {
    let snap = match snapshot(cri).await {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(target: "init-pro", error = %e, "kubelet: CRI snapshot failed");
            return;
        }
    };
    let wanted = desired.lock().await.clone();
    // Probe pass (Sprint 20 S1, T4.2 Scope B; handlers completed T4.8):
    // drive due probes — httpGet / tcpSocket / exec — for RUNNING
    // containers inside READY sandboxes that have an IP. The outcomes
    // feed both the plan (liveness restarts) and the status writer
    // (readiness gate). Sandboxes without an IP are skipped and their
    // probe status stays Unknown.
    let now = unix_now();
    // Exec probes ride the SAME staged-crictl seam the kubelet's local
    // exec route uses (server.rs, Q31) — `for_paths` is a pure path
    // lookup, cheap to redo per cycle; None without a staged crictl
    // (then exec probes simply fail, never crash the pass).
    let exec_ctl =
        runtime::CriCtl::for_paths(&runtime::AgentRuntimePaths::for_data_dir(&cfg.data_dir));
    probe_pass(&wanted, &snap, probes, dispatcher, now, exec_ctl.as_ref()).await;
    let keep: BTreeSet<String> = wanted.keys().cloned().collect();
    probes.prune(&keep);
    // Volume pass (Sprint 20 S2, T4.2 Scope B): materialize emptyDir dirs
    // and fingerprint-refreshed configMap/secret files BEFORE plan so the
    // CRI create (which mounts these host paths) sees them. Failures are
    // logged; the cycle retries.
    if let Err(e) = volumes::ensure_volumes(client, &wanted, &cfg.log_root()).await {
        tracing::warn!(target: "init-pro", error = %e, "kubelet: volume pass failed");
    }
    // Env pass (T4.7): resolve env/envFrom at CREATE time — fetched here
    // so `plan` (pure) sees the same objects the CRI config will carry.
    // A resolution error blocks the create; `plan` skips it and the
    // event pass below reports why. Env is never hot-updated (k8s parity).
    let mut env_table = env_fetch::resolve_table(client, &wanted).await;
    // GPU pass (T7.2, Q61): reconcile + guard + allocate whole devices;
    // failures fold into the env table (create-blocking, reported below).
    let gpu_prepared = crate::gpu::prepare_cycle(gpu, cfg, &wanted, &mut env_table, now);
    // T4.6 (Q39): the UTC date pinned into every sandbox log_directory
    // this cycle. Fixed per plan call: a container created before a
    // midnight rollover keeps writing into its own (older) date dir via
    // the fd containerd already holds open.
    let date = crate::log_rotate::today(SystemTime::now());
    let actions = sync::plan_with_gpu(
        &wanted,
        &snap,
        &cfg.sandbox_image,
        &cfg.log_root(),
        &date,
        probes,
        &env_table,
        Some(&gpu_prepared),
    );
    // Deleted pods needing no further teardown drop out of the desired map.
    {
        let mut map = desired.lock().await;
        map.retain(|k, v| !v.deleted || actions.iter().any(|a| a.pod_key() == Some(k.as_str())));
    }
    let outcomes = execute(cri, actions).await;
    // Review P2: a replacement that landed retires the replaced container's
    // probe state now (the next pass notes the new incarnation only once it
    // is RUNNING; until then the old liveness Failure must be gone).
    retire_replaced(&outcomes, probes);
    // GPU4 (Q61): release ledgers of finished teardowns against the
    // PRE-execute snapshot (one cycle later, cleanup_candidates parity).
    let _ = crate::gpu::release_finished_cycle(gpu, &wanted, &snap, now);
    for (action, res) in &outcomes {
        if let Err(e) = res {
            tracing::warn!(target: "init-pro", action = ?action, error = %e, "kubelet: CRI action failed");
        }
    }
    // T4.14 (Q55): Failed events for errored actions (EnsureImage misses
    // in host mode carry the stage/annotate remedies) + CreateContainer-
    // ConfigError events for invalid host-mounts annotations.
    sync::emit_action_error_events(
        client,
        &cfg.node_name,
        &wanted,
        &outcomes,
        last_action_events,
        &now_str(),
    )
    .await;
    crate::host_mounts::emit_error_events(
        client,
        &cfg.node_name,
        &wanted,
        last_host_events,
        &now_str(),
    )
    .await;
    // Env event pass (T4.7): POST upstream-parity CreateContainerConfigError
    // events for creates blocked by missing required ConfigMap/Secret refs
    // (deduped by pod/container+reason — one event per failure, not per cycle).
    env_fetch::emit_config_error_events(
        client,
        &cfg.node_name,
        &wanted,
        &snap,
        &env_table,
        last_env_events,
        &now_str(),
    )
    .await;
    // G62: declared-but-malformed/unsupported probes never run; report
    // them once per (incarnation, container, kind) so the operator sees why
    // the container stays NotReady.
    emit_invalid_probe_events(
        client,
        &cfg.node_name,
        &wanted,
        last_probe_events,
        &now_str(),
    )
    .await;
    // Pod dir cleanup (S2 volumes + C4 date logs): deleted pods (their
    // sandbox teardown ran in `execute` above) and orphaned sandboxes
    // release `<log_root>/<uid>` -- `volumes/` AND the date-shaped log
    // dirs, so a long-lived node does not keep one directory per pod ever
    // scheduled. Pods that never existed simply have no dir (cleanup
    // tolerates NotFound). Should a teardown have failed, the lingering
    // container only loses its already-doomed logs (its writer fd stays
    // valid, Q39) -- the same posture the S2 volume removal always had.
    for (key, uid) in cleanup_candidates(&wanted, &snap) {
        if let Err(e) = volumes::cleanup_volumes(&cfg.log_root(), &uid).await {
            tracing::warn!(target: "init-pro", pod = %key, error = %e, "kubelet: pod dir cleanup failed");
        }
    }
    // Status pass: PUT only when the semantic status actually changed.
    // G62: the dedupe key is the pod INCARNATION (`ns/name#uid:<uid>`), so
    // a same-name pod with a new UID always re-writes instead of skipping
    // against the previous incarnation's status.
    let now = now_str();
    for (key, view) in &wanted {
        if view.deleted {
            continue;
        }
        let identity = pod_identity(key, &view.uid);
        let status = build_pod_status(view, &snap, &now, probes, &cfg.node_ip);
        if matches!(last_status.get(&identity), Some(prev) if status_semantically_eq(prev, &status))
        {
            continue;
        }
        let body = merge_pod_for_status(&objects::pod_stub(view), &status);
        let path = format!(
            "/api/v1/namespaces/{ns}/pods/{name}/status",
            ns = view.namespace,
            name = view.name
        );
        match client.put_json(&path, &body).await {
            Ok((200, _)) => {
                last_status.insert(identity, status);
            }
            Ok((code, resp)) => {
                tracing::debug!(target: "init-pro", code = %code, %resp, "kubelet: status PUT rejected");
            }
            Err(e) => tracing::debug!(target: "init-pro", error = %e, "kubelet: status PUT failed"),
        }
    }
    let live: BTreeSet<String> = wanted
        .values()
        .map(|v| pod_identity(&v.key, &v.uid))
        .collect();
    last_status.retain(|k, _| live.contains(k));
    // C3 (bug sweep): disk-pressure-aware image GC. One statvfs per cycle
    // while the image root has space; a pressured root sweeps the CAS
    // (its walks run on the blocking pool -- D).
    crate::image_gc::pass(cri, &wanted).await;
}

/// Drive due probes (httpGet / tcpSocket / exec — T4.8) for RUNNING
/// containers of READY sandboxes that have an IP (Sprint 20 S1, T4.2
/// Scope B). The sandbox is selected by pod UID and the trackers are
/// scoped to the pod incarnation (G62): a same-name pod with a new UID
/// never inherits the old incarnation's probe results or probes the old
/// sandbox. Trackers arm from the first RUNNING observation — CRI
/// reports no container start time in S1, so that observation time is
/// the start proxy (initialDelaySeconds counts from it). Pods without
/// an IP are skipped entirely; their probe status stays Unknown until
/// a probe actually runs. `exec_ctl` is the staged-crictl driver exec
/// probes run through (`CriCtl::exec_container`, Q31 seam); `None`
/// turns every exec probe into a plain failure.
///
/// Second-round review — BOUNDED and CONCURRENT: due probes are handed
/// to the [`ProbeDispatcher`] (one task each, at most
/// `MAX_PROBES_IN_FLIGHT`) instead of being awaited inline one by one,
/// so one wedged endpoint no longer holds the sync cycle for its
/// `timeoutSeconds` nor makes N due probes cost the sum of their
/// timeouts. The pass waits for results only inside the dispatcher's
/// budget; late results fold at the next pass, a probe silent past its
/// timeout is observed as a failure, and every fold is fenced on the
/// container incarnation the probe actually ran against.
///
/// Bug sweep -- STARTUP GATE ([`dispatchable`]): a DECLARED startup probe
/// that has not Succeeded yet holds liveness and readiness (no dispatch, so
/// a slow-starting app no longer accumulates liveness Failures and restarts
/// the instant startup passes); once it Succeeded the startup probe is not
/// dispatched again and a late Startup result is latched out of the tracker.
pub(crate) async fn probe_pass(
    wanted: &BTreeMap<String, PodView>,
    snap: &Snapshot,
    probes: &mut PodProbeState,
    dispatcher: &mut ProbeDispatcher,
    now: u64,
    exec_ctl: Option<&runtime::CriCtl>,
) {
    // Results that landed since the previous pass, then probes that have
    // been silent past their timeout -- both before anything new goes out,
    // so a tracker is never dispatched twice for one round.
    dispatcher.drain(probes, now);
    dispatcher.expire(probes, now);
    let keep: BTreeSet<String> = wanted.keys().cloned().collect();
    dispatcher.prune(&keep);
    // Third-round review: collect EVERY due probe first, then dispatch in
    // the fair order (`order_due`: due age, then the probe key). The old
    // walk dispatched in pod-map order, so with more due probes than the
    // in-flight cap the lexicographic tail starved for as long as the head
    // stayed due. The seq + incarnation fences and the pass budget are
    // unchanged -- only WHO gets the slots next.
    let mut due: Vec<DueProbe> = Vec::new();
    for view in wanted.values() {
        if view.deleted {
            continue;
        }
        // G62: scope every tracker to the pod incarnation FIRST — a
        // same-name pod with a NEW uid starts from scratch (no inherited
        // probe Success/Failure) and probes its own sandbox below.
        probes.note_pod_uid(&view.key, &view.uid);
        let Some(sb) = ready_sandbox(&snap.sandboxes, &view.uid) else {
            continue;
        };
        let Some(host) = sb.ip.clone() else {
            continue;
        };
        for spec in &view.containers {
            let kinds = [
                (ProbeKind::Startup, spec.startup_probe.as_ref()),
                (ProbeKind::Readiness, spec.readiness_probe.as_ref()),
                (ProbeKind::Liveness, spec.liveness_probe.as_ref()),
            ];
            if !kinds.iter().any(|(_, p)| p.is_some()) {
                continue;
            }
            // Review P2: NO RUNNING incarnation to probe -- the planner
            // replaced the container and the new one is not up yet (or
            // already exited). Retire the pair: the previous incarnation's
            // liveness Failure must not outlive it (an OnFailure
            // replacement that exited 0 stays completed), and the results
            // the dispatcher still holds for it fail the fold fence.
            let Some(cv) = snap
                .containers
                .iter()
                .filter(|c| {
                    c.sandbox_id == sb.id && c.name == spec.name && c.state == "CONTAINER_RUNNING"
                })
                .max_by_key(|c| c.attempt)
            else {
                retire_incarnation(probes, &view.key, &spec.name);
                continue;
            };
            probes.note_incarnation(&view.key, &spec.name, &cv.id, cv.attempt);
            let state = probes.entry(&view.key, &spec.name);
            for (kind, pspec) in kinds {
                let Some(pspec) = pspec else { continue };
                if pspec.is_invalid() {
                    continue; // declared but unusable: never runs (G62)
                }
                // Startup gate (bug-sweep, `dispatch::dispatchable`):
                // liveness/readiness wait for a DECLARED startup probe's
                // Success; startup itself stops once it succeeded. A gated
                // kind is neither armed nor dispatched this pass.
                if !dispatchable(state, kind, spec.startup_probe.is_some()) {
                    continue;
                }
                let tracker = state.tracker(kind);
                tracker.arm(now, pspec);
                if !tracker.due(now) {
                    continue;
                }
                // Handler dispatch (T4.8): httpGet and tcpSocket go
                // over the pod network (pod IP as `host`); exec runs
                // in the live container incarnation via crictl.
                let key = ProbeKey {
                    pod_key: view.key.clone(),
                    uid: view.uid.clone(),
                    container: spec.name.clone(),
                    kind,
                    container_id: cv.id.clone(),
                };
                if dispatcher.is_running(&key) {
                    continue; // in flight: folds with its result or expiry
                }
                due.push(DueProbe {
                    key,
                    attempt: cv.attempt,
                    spec: pspec.clone(),
                    host: host.clone(),
                    due_at: tracker.next_probe_at.unwrap_or(now),
                });
            }
        }
    }
    // Fair order (third-round review): oldest due first, deterministic key
    // tie-break -- the cap rotates across pods instead of fixing the head.
    order_due(&mut due);
    for probe in due {
        if dispatcher.is_full() {
            tracing::debug!(
                target: "init-pro",
                in_flight = dispatcher.in_flight(),
                "kubelet: probe pass at the in-flight cap; due probes deferred"
            );
            break; // the rest stay due; the oldest of them go first next pass
        }
        dispatcher.dispatch(probe.key, probe.attempt, &probe.spec, &probe.host, exec_ctl);
    }
    dispatcher.settle(probes, now).await;
}

/// The incarnation noted for a container with NO live (RUNNING) CRI
/// container to probe (review P2): an id no backend can report, so every
/// result the dispatcher still holds for the previous incarnation fails the
/// `tracks_incarnation` fold fence.
const NO_LIVE_INCARNATION: &str = "\0retired";

/// Retire the probe state of one (pod, container) incarnation (review P2):
/// the trackers start clean and the fold fence advances past every result
/// dispatched so far, so a late result of the replaced container never
/// reaches the next incarnation. The next RUNNING observation notes the
/// real incarnation and takes over the pair.
fn retire_incarnation(probes: &mut PodProbeState, pod_key: &str, container: &str) {
    probes.note_incarnation(pod_key, container, NO_LIVE_INCARNATION, 0);
}

/// Retire the probe state of every container whose replacement `execute`
/// landed (review P2): the create succeeded AND every removal of the pod's
/// previous containers succeeded, so the incarnation the trackers describe
/// is gone. A failed removal keeps the state on purpose -- the old
/// container is still there and its liveness Failure drives the retry.
fn retire_replaced(outcomes: &[(sync::Action, Result<(), String>)], probes: &mut PodProbeState) {
    for (action, res) in outcomes {
        let (sync::Action::CreateStartContainer { pod_key, ccfg, .. }, Ok(())) = (action, res)
        else {
            continue;
        };
        let removed_cleanly = outcomes.iter().all(|(a, r)| match a {
            sync::Action::RemoveContainer { pod_key: k, .. } if k == pod_key => r.is_ok(),
            _ => true,
        });
        if removed_cleanly {
            retire_incarnation(probes, pod_key, &ccfg.metadata.name);
        }
    }
}

/// Pods whose volumes may be released (Sprint 20 S2): deleted pods still
/// in the desired map (tombstones carry the uid) plus sandboxed pods
/// absent from it (hard-deleted or rescheduled away — the uid comes from
/// the sandbox). Sorted + deduped so cleanup runs once per pod.
fn cleanup_candidates(
    wanted: &BTreeMap<String, PodView>,
    snap: &Snapshot,
) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for (key, view) in wanted {
        if view.deleted {
            out.push((key.clone(), view.uid.clone()));
        }
    }
    for sb in &snap.sandboxes {
        if sb.name.is_empty() || sb.uid.is_empty() {
            continue; // garbage sandbox without identity: nothing to clean
        }
        let key = format!("{}/{}", sb.namespace, sb.name);
        if !wanted.contains_key(&key) {
            out.push((key, sb.uid.clone()));
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Unix seconds now; 0 on clock errors (degrades to "immediately due",
/// which is safe: probe scheduling only ever fires early).
fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
#[path = "runner_tests.rs"] // config/event/cleanup cases (file size limit)
mod tests;
