//! Agent/server LLM runtime + LLM Router wiring helpers split out of `runtime.rs`
//! to keep `crates/cli/src/runtime.rs` strictly under the 800-line cap (TODOs **04-2**, **05-2**).
#![forbid(unsafe_code)]

use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};

use infra::{Config, Shutdown};
use tokio::task::JoinHandle;

/// Open one shared [`kubelet::gpu::GpuHandle`] for the node agent.
pub(crate) fn open_shared_gpu(
    data_dir: &Path,
    inventory: kubelet::GpuInventorySource,
) -> kubelet::gpu::GpuHandle {
    Arc::new(Mutex::new(kubelet::GpuRuntime::open(data_dir, inventory)))
}

/// Build the kubelet config shared by both runtimes (T4.2/T4.12).
pub(crate) fn kubelet_config(
    url: &str,
    node: &str,
    kubelet_addr: &Option<(String, u16)>,
    cfg: &Config,
    token: &Option<String>,
) -> kubelet::KubeletConfig {
    match kubelet_addr {
        Some((ip, port)) => kubelet::KubeletConfig::new(url, node, cfg.data_dir.clone())
            .with_node_ip(ip.clone())
            .with_kubelet_port(*port)
            .with_server_token(token.clone()),
        None => kubelet::KubeletConfig::new(url, node, cfg.data_dir.clone())
            .with_server_token(token.clone()),
    }
}

/// Spawn `kubelet::llms` sharing the node's GPU handle (or opening one if
/// kubelet was disabled) and append its tasks to `kubelet_drain`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_node_llms(
    url: &str,
    node: &str,
    kubelet_addr: &Option<(String, u16)>,
    data_dir: &Path,
    server_token: &Option<String>,
    gpu_inventory: &kubelet::GpuInventorySource,
    shared_gpu: Option<kubelet::gpu::GpuHandle>,
    backend: Option<Arc<dyn kubelet::CriBackend>>,
    shutdown: Shutdown,
    kubelet_drain: &mut Option<Vec<JoinHandle<()>>>,
) {
    let llm_gpu = shared_gpu.unwrap_or_else(|| open_shared_gpu(data_dir, gpu_inventory.clone()));
    let llm_ip = kubelet_addr
        .as_ref()
        .map(|(ip, _)| ip.clone())
        .unwrap_or_else(|| kubelet::detect_outbound_ip(url));
    let mut lc = kubelet::LlmRunnerConfig::new(
        url.to_string(),
        node.to_string(),
        llm_ip,
        data_dir.to_path_buf(),
    );
    lc.server_token = server_token.clone();
    lc.backend = backend;
    let handles = kubelet::spawn_llm_runner(lc, llm_gpu, shutdown);
    let mut drain = kubelet_drain.take().unwrap_or_default();
    drain.extend(handles);
    *kubelet_drain = Some(drain);
}

/// Spawn the built-in openrusty LLM Router backed by in-process `StorageBackend`
/// on `init-pro server --llm-router-listen <ADDR>` (TODO **05-2**).
pub(crate) async fn spawn_server_llm_router(
    listen: SocketAddr,
    store: Arc<dyn storage::StorageBackend>,
    shutdown: Shutdown,
) -> std::io::Result<JoinHandle<()>> {
    let (rx, watch_task) =
        router::supervise_llm_storage_with_host_peers(store, true, shutdown.clone());
    let plugins = router::RouterPluginsSpec::LlmFullStack(router::LlmPluginStackConfig::from_env());
    let gw = router::spawn_llm_gateway(listen, rx, plugins, shutdown).await?;
    Ok(tokio::spawn(async move {
        gw.wait().await;
        let _ = watch_task.await;
    }))
}

/// Spawn the built-in openrusty LLM Router backed by apiserver HTTP LIST+WATCH
/// on `init-pro agent --llm-router-listen <ADDR>` (TODO **05-2**).
pub(crate) async fn spawn_agent_llm_router(
    listen: Option<SocketAddr>,
    url: &str,
    token: &Option<String>,
    shutdown: Shutdown,
    kubelet_drain: &mut Option<Vec<JoinHandle<()>>>,
) -> std::io::Result<()> {
    let Some(addr) = listen else {
        return Ok(());
    };
    let (rx, watch_task) = router::supervise_llm_http_with_host_peers(
        url.to_string(),
        token.clone(),
        true,
        shutdown.clone(),
    );
    let plugins = router::RouterPluginsSpec::LlmFullStack(router::LlmPluginStackConfig::from_env());
    let gw = router::spawn_llm_gateway(addr, rx, plugins, shutdown).await?;
    let task = tokio::spawn(async move {
        gw.wait().await;
        let _ = watch_task.await;
    });
    let mut drain = kubelet_drain.take().unwrap_or_default();
    drain.push(task);
    *kubelet_drain = Some(drain);
    Ok(())
}
