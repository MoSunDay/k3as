//! Single-attempt `Llm` execution engine: atomic GPU reservation, `orlm`
//! lifecycle supervision (`Loading` -> `Warmup` -> `Ready` / `Swapping` /
//! `Degraded` / `Failed`), graceful `SIGTERM`->`SIGKILL` drain, and guaranteed
//! GPU ledger release BEFORE `SlotGuard` drops (TODO **04-2**).
#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use api::llm::{
    LlmCondition, LlmMetrics, LlmStatus, PHASE_DEGRADED, PHASE_FAILED, PHASE_LOADING,
    PHASE_PENDING, PHASE_READY, PHASE_SWAPPING, PHASE_WARMUP,
};
use tokio::process::{Child, Command};
use tokio::sync::watch;

use crate::cri_backend::CriBackend;
use crate::gpu::device::inject_gpu_runtime_env;
use crate::gpu::inventory::Totals;
use crate::gpu::lease::{OwnerKind, SlotWant};
use crate::gpu::{self, GpuHandle};
use crate::http::HttpJson;
use crate::llms_compile::{compile_orlm_argv, isolated_spill_dir};
use crate::llms_engine::{
    is_engine_container_running, start_via_engine, stop_via_engine, EngineLaunch,
};
use crate::llms_probe::{probe_local_orlm, LlmHealthVerdict};
use crate::llms_spec::{
    build_status_put_body, effective_serve_port, llm_status_path, remove_pid_file,
    requested_gpu_count, send_sigterm, write_pid_file, LlmRecord,
};

/// Node-side configuration for the `Llm` runner loop.
#[derive(Clone)]
pub struct LlmRunnerConfig {
    pub server_url: String,
    pub node_name: String,
    pub node_ip: String,
    pub data_dir: PathBuf,
    pub server_token: Option<String>,
    pub server_ca_pem: Option<Vec<u8>>,
    /// Explicit `orlm` binary path override (tests/e2e); `None` uses
    /// `runtime::orlm::resolve_orlm_binary(&data_dir)`.
    pub orlm_bin_override: Option<PathBuf>,
    /// Optional built-in `clone3` CRI backend (TODO 04-3); `Some` runs `orlm serve` inside `clone3`.
    pub probe_interval: Duration,
    pub probe_timeout: Duration,
    pub startup_timeout: Duration,
    pub stop_grace: Duration,
    pub retry_base_delay: Duration,
    pub retry_max_delay: Duration,
    pub backend: Option<Arc<dyn CriBackend>>,
}

impl std::fmt::Debug for LlmRunnerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LlmRunnerConfig")
            .field("server_url", &self.server_url)
            .field("node_name", &self.node_name)
            .field("node_ip", &self.node_ip)
            .field("has_backend", &self.backend.is_some())
            .finish()
    }
}

impl LlmRunnerConfig {
    pub fn new(server_url: String, node_name: String, node_ip: String, data_dir: PathBuf) -> Self {
        Self {
            server_url,
            node_name,
            node_ip,
            data_dir,
            server_token: None,
            server_ca_pem: None,
            orlm_bin_override: None,
            probe_interval: Duration::from_secs(2),
            probe_timeout: Duration::from_secs(2),
            startup_timeout: Duration::from_secs(600),
            stop_grace: Duration::from_secs(10),
            retry_base_delay: Duration::from_secs(2),
            retry_max_delay: Duration::from_secs(60),
            backend: None,
        }
    }
}

/// Outcome of one supervised `Llm` attempt (drives backoff vs clean stop).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttemptOutcome {
    /// Cleanly stopped due to cancellation / deletion / recreate / shutdown.
    StoppedCleanly,
    /// Needs exponential backoff before re-attempting (runner missing, GPU
    /// busy, startup failure, or unexpected crash).
    Backoff,
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn now_rfc3339() -> String {
    common::time::now_rfc3339(now_unix())
}

fn make_cond(status: &str, reason: &str, message: &str) -> Vec<LlmCondition> {
    vec![LlmCondition {
        type_: "Ready".to_string(),
        status: status.to_string(),
        reason: reason.to_string(),
        message: message.to_string(),
        last_transition_time: Some(now_rfc3339()),
    }]
}

async fn write_status(client: &HttpJson, rec: &LlmRecord, status: &LlmStatus) {
    let path = llm_status_path(&rec.namespace, &rec.name);
    let body = build_status_put_body(rec, status);
    match client.put_json(&path, &body).await {
        Ok((code, _)) if (200..300).contains(&code) || code == 404 => {}
        Ok((code, resp)) => {
            tracing::warn!(
                target: "init-pro",
                llm = %rec.key,
                code,
                resp = %resp,
                "kubelet::llms: /status PUT rejected"
            );
        }
        Err(e) => {
            tracing::warn!(
                target: "init-pro",
                llm = %rec.key,
                error = %e,
                "kubelet::llms: /status PUT failed"
            );
        }
    }
}

fn resolve_binary(
    cfg: &LlmRunnerConfig,
) -> Result<runtime::orlm::OrlmBinary, runtime::orlm::OrlmResolveError> {
    if let Some(bin) = &cfg.orlm_bin_override {
        runtime::orlm::resolve_orlm_binary_from(
            Some(bin.as_path()),
            None,
            &cfg.data_dir,
            std::path::Path::new(runtime::orlm::PREINSTALLED_ORLM_BIN),
        )
    } else {
        runtime::orlm::resolve_orlm_binary(&cfg.data_dir)
    }
}

fn reserve_gpus(gpu: &GpuHandle, rec: &LlmRecord) -> Result<Vec<u64>, String> {
    let res = &rec.spec.gpu.resource;
    let count = requested_gpu_count(&rec.spec);
    let want = if !rec.spec.gpu.device_indices.is_empty() {
        SlotWant::explicit("orlm", res, rec.spec.gpu.device_indices.clone())
    } else {
        SlotWant::contiguous("orlm", res, count)
    };
    let mut guard = gpu::lock(gpu);
    let total_map = match guard.totals() {
        Totals::Measured(map) => map,
        Totals::NotMeasured => return Err("GPU inventory not yet measured".to_string()),
    };
    let allocs = guard
        .ledger
        .allocate_llm(&rec.uid, &[want], &total_map, now_unix())?;
    let devs = allocs.get("orlm").cloned().unwrap_or_default();
    if let Err(e) = guard.ledger.save() {
        let _ = guard
            .ledger
            .release_owner(OwnerKind::Llm, &rec.uid, now_unix(), "save-failed");
        return Err(format!("gpu ledger save failed: {e}"));
    }
    Ok(devs)
}

fn release_gpus(gpu: &GpuHandle, uid: &str, reason: &str) {
    let mut guard = gpu::lock(gpu);
    if guard
        .ledger
        .release_owner(OwnerKind::Llm, uid, now_unix(), reason)
    {
        if let Err(e) = guard.ledger.save() {
            tracing::warn!(
                target: "init-pro",
                uid,
                error = %e,
                "kubelet::llms: gpu ledger save after release failed"
            );
        }
    }
}

/// Gracefully terminate `child` (`SIGTERM` -> bounded wait -> `SIGKILL` -> reap).
async fn stop_child(child: &mut Child, grace: Duration) {
    if let Some(pid) = child.id() {
        let _ = send_sigterm(pid);
    }
    if tokio::time::timeout(grace, child.wait()).await.is_err() {
        let _ = child.kill().await;
        let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
    }
}

/// Run ONE supervised attempt of `rec` while the caller holds [`SlotGuard`].
///
/// Guarantees: on EVERY exit path (cancel, crash, startup timeout), the child
/// process is reaped, pidfile removed, GPU ledger released, and cleared status
/// reported BEFORE returning (so `SlotGuard` never drops while GPUs are busy).
pub async fn run_llm_attempt(
    cfg: &LlmRunnerConfig,
    client: &Arc<HttpJson>,
    gpu: &GpuHandle,
    rec: &LlmRecord,
    mut cancel_rx: watch::Receiver<bool>,
) -> AttemptOutcome {
    if !*cancel_rx.borrow() {
        return AttemptOutcome::StoppedCleanly;
    }

    // 1. Resolve verified orlm binary (missing -> Pending/OrlmRunnerMissing).
    let bin = match resolve_binary(cfg) {
        Ok(b) => b,
        Err(err) => {
            let st = LlmStatus {
                phase: PHASE_PENDING.to_string(),
                node_name: Some(cfg.node_name.clone()),
                conditions: make_cond("False", err.reason, &err.message),
                ..Default::default()
            };
            write_status(client, rec, &st).await;
            return AttemptOutcome::Backoff;
        }
    };

    // 2. Atomically reserve GPUs in node ledger under OwnerKind::Llm.
    let allocated = match reserve_gpus(gpu, rec) {
        Ok(devs) => devs,
        Err(msg) => {
            let st = LlmStatus {
                phase: PHASE_PENDING.to_string(),
                node_name: Some(cfg.node_name.clone()),
                conditions: make_cond("False", "GpuUnavailable", &msg),
                ..Default::default()
            };
            write_status(client, rec, &st).await;
            return AttemptOutcome::Backoff;
        }
    };

    // Re-check cancel right after booking (pre-spawn fence).
    if !*cancel_rx.borrow() {
        release_gpus(gpu, &rec.uid, "cancelled-before-spawn");
        return AttemptOutcome::StoppedCleanly;
    }

    let port = effective_serve_port(rec);
    let endpoint = format!("http://{}:{port}", cfg.node_ip);
    let mut status = LlmStatus {
        phase: PHASE_LOADING.to_string(),
        node_name: Some(cfg.node_name.clone()),
        allocated_gpus: allocated.clone(),
        endpoint: Some(endpoint.clone()),
        conditions: make_cond(
            "False",
            "Loading",
            "Starting ORLM process and loading model weights",
        ),
        ..Default::default()
    };
    write_status(client, rec, &status).await;

    // 3. Launch `orlm serve` via clone3 EngineBackend when configured, else
    //    direct subprocess fallback (both write to log_rotate.rs CRI log path).
    let mut engine_launch: Option<EngineLaunch> = None;
    let mut direct_child: Option<Child> = None;
    if let Some(backend) = &cfg.backend {
        match start_via_engine(backend, rec, &bin.path, &allocated, port, &cfg.data_dir, 0).await {
            Ok(launch) => engine_launch = Some(launch),
            Err(e) => {
                tracing::warn!(target: "init-pro", llm = %rec.key, error = %e, "kubelet::llms: engine launch failed");
                release_gpus(gpu, &rec.uid, "engine-launch-failed");
                status.phase = PHASE_FAILED.to_string();
                status.allocated_gpus.clear();
                status.conditions = make_cond("False", "EngineLaunchFailed", &e);
                write_status(client, rec, &status).await;
                return AttemptOutcome::Backoff;
            }
        }
    } else {
        let spill_dir = isolated_spill_dir(rec, &cfg.data_dir);
        let pass_spill = rec.spec.runtime.spill_dir.is_some();
        if pass_spill {
            let _ = std::fs::create_dir_all(&spill_dir);
        }
        let args = compile_orlm_argv(
            rec,
            &allocated,
            "0.0.0.0",
            port,
            pass_spill.then_some(spill_dir.as_path()),
        );
        let mut gpu_env: Vec<(String, String)> = Vec::new();
        inject_gpu_runtime_env(&mut gpu_env, &rec.spec.gpu.resource, &allocated);
        let log_dir = cfg
            .data_dir
            .join("pods")
            .join(&rec.uid)
            .join(crate::log_rotate::today(SystemTime::now()));
        let _ = std::fs::create_dir_all(&log_dir);
        let log_path = log_dir.join("orlm.0.log");
        let (out_io, err_io) = match std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
        {
            Ok(f) => {
                let err_f = f
                    .try_clone()
                    .map(Stdio::from)
                    .unwrap_or_else(|_| Stdio::null());
                (Stdio::from(f), err_f)
            }
            Err(_) => (Stdio::null(), Stdio::null()),
        };
        let mut cmd = Command::new(&bin.path);
        cmd.args(&args)
            .stdin(Stdio::null())
            .stdout(out_io)
            .stderr(err_io)
            .kill_on_drop(true);
        for (k, v) in gpu_env {
            cmd.env(k, v);
        }
        match cmd.spawn() {
            Ok(c) => {
                if let Some(pid) = c.id() {
                    write_pid_file(&cfg.data_dir, &rec.uid, pid);
                }
                direct_child = Some(c);
            }
            Err(e) => {
                release_gpus(gpu, &rec.uid, "spawn-failed");
                status.phase = PHASE_FAILED.to_string();
                status.allocated_gpus.clear();
                status.conditions = make_cond(
                    "False",
                    "SpawnFailed",
                    &format!("spawn {}: {e}", bin.path.display()),
                );
                write_status(client, rec, &status).await;
                return AttemptOutcome::Backoff;
            }
        }
    }

    // 4. Supervise clone3 container / subprocess + probe state machine.
    let started_at = Instant::now();
    let mut ready_once = false;
    let first_delay = cfg.probe_interval.min(Duration::from_millis(250));
    let mut tick = tokio::time::interval_at(
        tokio::time::Instant::now() + first_delay,
        cfg.probe_interval,
    );
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let (outcome, release_reason, exit_msg) = loop {
        tokio::select! {
            changed = cancel_rx.changed() => {
                if changed.is_err() || !*cancel_rx.borrow() {
                    if let (Some(b), Some(l)) = (&cfg.backend, &engine_launch) {
                        stop_via_engine(b, l).await;
                    }
                    if let Some(c) = direct_child.as_mut() {
                        stop_child(c, cfg.stop_grace).await;
                    }
                    break (AttemptOutcome::StoppedCleanly, "cancelled", None);
                }
            }
            wait_res = async {
                match direct_child.as_mut() {
                    Some(c) => c.wait().await,
                    None => std::future::pending().await,
                }
            } => {
                let msg = match wait_res {
                    Ok(s) => format!("orlm exited unexpectedly ({s})"),
                    Err(e) => format!("orlm wait error: {e}"),
                };
                break (AttemptOutcome::Backoff, "process-exited", Some(msg));
            }
            _ = tick.tick() => {
                if let (Some(b), Some(l)) = (&cfg.backend, &engine_launch) {
                    if matches!(is_engine_container_running(b, &l.container_id).await, Ok(false)) {
                        tracing::warn!(target: "init-pro", llm = %rec.key, container = %l.container_id, "kubelet::llms: clone3 container exited unexpectedly");
                        stop_via_engine(b, l).await;
                        break (AttemptOutcome::Backoff, "container-exited", Some("orlm clone3 container exited unexpectedly".to_string()));
                    }
                }
                let snap = probe_local_orlm(port, cfg.probe_timeout).await;
                let prev = status.clone();
                match snap.verdict {
                    LlmHealthVerdict::Loading if !ready_once => {
                        status.phase = PHASE_LOADING.to_string();
                        status.conditions = make_cond("False", "Loading", "Loading model weights");
                    }
                    LlmHealthVerdict::Loading => {}
                    LlmHealthVerdict::Warmup => {
                        status.phase = PHASE_WARMUP.to_string();
                        status.conditions = make_cond("False", "Warmup", "Warming up CUDA graphs");
                    }
                    LlmHealthVerdict::Ready { max_context_tokens } => {
                        ready_once = true;
                        status.phase = PHASE_READY.to_string();
                        status.loaded_models = snap.loaded_models;
                        status.resident_models = snap.resident_models;
                        if let Some(ctx) = max_context_tokens {
                            status.metrics.get_or_insert_with(LlmMetrics::default).max_context_tokens = Some(ctx);
                        }
                        status.conditions = make_cond("True", "Serving", "ORLM inference server ready");
                    }
                    LlmHealthVerdict::Swapping => {
                        status.phase = PHASE_SWAPPING.to_string();
                        status.loaded_models = snap.loaded_models;
                        status.resident_models = snap.resident_models;
                        status.conditions = make_cond("False", "Swapping", "Hot-swapping GPU model");
                    }
                    LlmHealthVerdict::Unhealthy(err) => {
                        if ready_once {
                            status.phase = PHASE_DEGRADED.to_string();
                            status.conditions = make_cond("False", "ProbeFailed", &err);
                        } else if started_at.elapsed() >= cfg.startup_timeout {
                            if let (Some(b), Some(l)) = (&cfg.backend, &engine_launch) {
                                stop_via_engine(b, l).await;
                            }
                            if let Some(c) = direct_child.as_mut() {
                                stop_child(c, cfg.stop_grace).await;
                            }
                            break (AttemptOutcome::Backoff, "startup-timeout", Some(format!("orlm startup timed out after {:?}: {err}", cfg.startup_timeout)));
                        }
                    }
                }
                if status != prev {
                    write_status(client, rec, &status).await;
                }
            }
        }
    };

    // 5. Guaranteed teardown & GPU ledger release BEFORE SlotGuard drops.
    remove_pid_file(&cfg.data_dir, &rec.uid);
    release_gpus(gpu, &rec.uid, release_reason);

    if let Some(msg) = exit_msg {
        status.phase = PHASE_FAILED.to_string();
        status.allocated_gpus.clear();
        status.loaded_models.clear();
        status.conditions = make_cond("False", "ProcessExited", &msg);
        write_status(client, rec, &status).await;
    } else {
        // Clean stop (e.g. teardown_hold / recreate / deletion): clear
        // allocatedGpus so controllers::llm teardown_hold observes exit.
        status.allocated_gpus.clear();
        status.loaded_models.clear();
        status.phase = PHASE_PENDING.to_string();
        status.conditions = make_cond("False", "Stopped", "ORLM stopped and GPUs released");
        write_status(client, rec, &status).await;
    }
    outcome
}
