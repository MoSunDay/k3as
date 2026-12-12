//! Agent-side `kubelet::llms` wiring helper split out of `runtime.rs` to keep
//! `crates/cli/src/runtime.rs` strictly under the 800-line cap (TODO **04-2**).
#![forbid(unsafe_code)]

use std::path::Path;
use std::sync::{Arc, Mutex};

use tokio::task::JoinHandle;

/// Open one shared [`kubelet::gpu::GpuHandle`] for the node agent.
pub(crate) fn open_shared_gpu(
    data_dir: &Path,
    inventory: kubelet::GpuInventorySource,
) -> kubelet::gpu::GpuHandle {
    Arc::new(Mutex::new(kubelet::GpuRuntime::open(data_dir, inventory)))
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
    shutdown: infra::Shutdown,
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
