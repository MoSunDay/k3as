//! Built-in `clone3` container lifecycle driver for `kubelet::llms` (TODO **04-3**).
//!
//! Launches `orlm serve` through the shared [`CriBackend`] (`EngineBackend`)
//! with Q60 host-direct `clone3` isolation, `:ro` model mounts, isolated `:rw`
//! spill volumes, cgroup v2 limits, and `log_rotate.rs` CRI log files.
#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use crate::cri_backend::CriBackend;
use crate::llms_compile::{compile_llm_cri_configs, LABEL_WORKLOAD_KIND, WORKLOAD_KIND_LLM};
use crate::llms_spec::LlmRecord;

/// Live container handles owned by one `clone3` `Llm` attempt.
#[derive(Clone, Debug)]
pub struct EngineLaunch {
    pub sandbox_id: String,
    pub container_id: String,
    pub spill_dir: PathBuf,
    pub log_file: PathBuf,
}

/// Start one `Llm` instance inside the built-in `clone3` engine.
#[allow(clippy::too_many_arguments)]
pub async fn start_via_engine(
    backend: &Arc<dyn CriBackend>,
    rec: &LlmRecord,
    bin_path: &Path,
    allocated_gpus: &[u64],
    port: u16,
    data_dir: &Path,
    attempt: u32,
) -> Result<EngineLaunch, String> {
    let log_root = data_dir.join("pods");
    let date = crate::log_rotate::today(SystemTime::now());
    let (pcfg, ccfg, spill_dir) = compile_llm_cri_configs(
        rec,
        bin_path,
        allocated_gpus,
        "0.0.0.0",
        port,
        data_dir,
        &log_root,
        &date,
        attempt,
    );
    fs::create_dir_all(&pcfg.log_directory)
        .map_err(|e| format!("mkdir log_dir {}: {e}", pcfg.log_directory))?;
    fs::create_dir_all(&spill_dir)
        .map_err(|e| format!("mkdir spill_dir {}: {e}", spill_dir.display()))?;
    let log_file = PathBuf::from(&pcfg.log_directory).join(&ccfg.log_path);

    let sandbox_id = backend.run_pod_sandbox(&pcfg).await?;
    let container_id = match backend.create_container(&sandbox_id, &ccfg, &pcfg).await {
        Ok(id) => id,
        Err(e) => {
            let _ = backend.stop_pod_sandbox(&sandbox_id).await;
            let _ = backend.remove_pod_sandbox(&sandbox_id).await;
            return Err(e);
        }
    };
    if let Err(e) = backend.start_container(&container_id).await {
        cleanup_failed_launch(backend, &sandbox_id, &container_id).await;
        return Err(e);
    }
    // Wait briefly for the engine pump to receive StreamEvent::Started so the
    // container leaves CONTAINER_CREATED before supervision polls liveness.
    if let Err(e) = wait_until_running(backend, &container_id, Duration::from_secs(5)).await {
        cleanup_failed_launch(backend, &sandbox_id, &container_id).await;
        return Err(e);
    }
    Ok(EngineLaunch {
        sandbox_id,
        container_id,
        spill_dir,
        log_file,
    })
}

async fn cleanup_failed_launch(
    backend: &Arc<dyn CriBackend>,
    sandbox_id: &str,
    container_id: &str,
) {
    let _ = backend.stop_container(container_id).await;
    let _ = backend.remove_container(container_id).await;
    let _ = backend.stop_pod_sandbox(sandbox_id).await;
    let _ = backend.remove_pod_sandbox(sandbox_id).await;
}

async fn wait_until_running(
    backend: &Arc<dyn CriBackend>,
    container_id: &str,
    timeout: Duration,
) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    loop {
        let list = backend.list_containers().await?;
        let Some(c) = list.iter().find(|c| c.id == container_id) else {
            return Err(format!(
                "orlm clone3 container {container_id} vanished during startup"
            ));
        };
        if c.state.eq_ignore_ascii_case("CONTAINER_RUNNING")
            || c.state.eq_ignore_ascii_case("running")
        {
            return Ok(());
        }
        if c.state.eq_ignore_ascii_case("CONTAINER_EXITED")
            || c.state.eq_ignore_ascii_case("exited")
        {
            return Err(format!(
                "orlm clone3 container exited during startup (exit_code={})",
                c.exit_code
            ));
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "orlm clone3 container stuck in {} after {}s",
                c.state,
                timeout.as_secs()
            ));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Check whether an engine-managed `Llm` container is still running.
pub async fn is_engine_container_running(
    backend: &Arc<dyn CriBackend>,
    container_id: &str,
) -> Result<bool, String> {
    let list = backend.list_containers().await?;
    Ok(list
        .iter()
        .find(|c| c.id == container_id)
        .map(|c| {
            c.state.eq_ignore_ascii_case("CONTAINER_RUNNING")
                || c.state.eq_ignore_ascii_case("running")
        })
        .unwrap_or(false))
}

/// Stop and remove the `clone3` container + sandbox (idempotent on NotFound).
pub async fn stop_via_engine(backend: &Arc<dyn CriBackend>, launch: &EngineLaunch) {
    let _ = backend.stop_container(&launch.container_id).await;
    let _ = backend.remove_container(&launch.container_id).await;
    let _ = backend.stop_pod_sandbox(&launch.sandbox_id).await;
    let _ = backend.remove_pod_sandbox(&launch.sandbox_id).await;
}

/// On kubelet startup, clean up any orphan `Llm`-labeled `clone3` sandboxes &
/// containers left behind by a crashed kubelet.
pub async fn sweep_orphan_llm_sandboxes(
    backend: &Arc<dyn CriBackend>,
    _live_uids: &BTreeSet<String>,
) -> usize {
    let mut cleaned = 0usize;
    if let Ok(containers) = backend.list_containers().await {
        for c in containers {
            if c.labels.get(LABEL_WORKLOAD_KIND).map(String::as_str) == Some(WORKLOAD_KIND_LLM) {
                let _ = backend.stop_container(&c.id).await;
                let _ = backend.remove_container(&c.id).await;
                cleaned += 1;
            }
        }
    }
    if let Ok(sandboxes) = backend.list_sandboxes().await {
        for sb in sandboxes {
            if sb.labels.get(LABEL_WORKLOAD_KIND).map(String::as_str) == Some(WORKLOAD_KIND_LLM) {
                let _ = backend.stop_pod_sandbox(&sb.id).await;
                let _ = backend.remove_pod_sandbox(&sb.id).await;
                cleaned += 1;
            }
        }
    }
    cleaned
}
