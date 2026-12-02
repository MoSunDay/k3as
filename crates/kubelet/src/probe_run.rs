//! Probe HANDLER RUNNERS (T4.2 Sprint 20 S1 / T4.8): the three handler
//! executions the dispatcher (`probes::dispatch`) spawns -- HTTP GET
//! against the pod IP, TCP connect-then-close, exec through the staged
//! crictl seam -- each bounded by the probe's `timeoutSeconds` and
//! returning every outcome as a value. Re-exported by `probes`.

use std::time::Duration;

use crate::http::HttpJson;
use crate::probes::HttpGetSpec;
use runtime::CriCtl;

/// One exec probe (T4.8): run `command` in the LIVE container incarnation
/// (the id the probe pass dispatched against) via the staged-crictl seam --
/// the same `CriCtl::exec_container` primitive behind the kubelet's local
/// exec route (Q31). Missing crictl, spawn/io/timeout errors: plain
/// failures (observed `false`).
pub(crate) async fn run_exec_probe(
    ctl: Option<&CriCtl>,
    container_id: &str,
    command: &[String],
    timeout: Duration,
) -> Result<(), String> {
    let ctl = ctl.ok_or_else(|| "exec probe: no staged crictl binary (T4.1)".to_string())?;
    let (rc, out) = ctl
        .exec_container(container_id, command, timeout)
        .await
        .map_err(|e| format!("exec probe in {container_id} failed: {e}"))?;
    if exec_probe_healthy(rc) {
        Ok(())
    } else {
        Err(format!(
            "exec probe in {container_id} exited {rc}: {}",
            out.trim()
        ))
    }
}

/// Run one HTTP probe against `host:port_override` (Success = 2xx/3xx;
/// anything else, connect errors, and timeouts are failures as values).
/// Bounded by `timeout` (upstream `timeoutSeconds`, default 1s).
pub async fn run_http_probe(
    spec: &HttpGetSpec,
    host: &str,
    port_override: u16,
    timeout: Duration,
) -> Result<(), String> {
    let client = HttpJson::parse_url(&format!("http://{host}:{port_override}"))
        .map_err(|e| format!("probe target http://{host}:{port_override}: {e}"))?;
    let path = match spec.path.as_str() {
        "" => "/".to_string(),
        p if p.starts_with('/') => p.to_string(),
        p => format!("/{p}"),
    };
    match tokio::time::timeout(timeout, client.request("GET", &path, None)).await {
        Err(_) => Err(format!("probe GET {path} timed out after {timeout:?}")),
        Ok(Err(e)) => Err(format!("probe GET {path} failed: {e}")),
        Ok(Ok((code, _))) if (200..400).contains(&code) => Ok(()),
        Ok(Ok((code, _))) => Err(format!("probe GET {path} returned status {code}")),
    }
}

/// Run one TCP probe (T4.8): connect to `host:port` bounded by `timeout`
/// (upstream `timeoutSeconds`, default 1s). Success = connect
/// established, then the socket drops -- "connect then close", upstream
/// `pkg/kubelet/prober` TCP semantics (no data exchanged).
pub async fn run_tcp_probe(host: &str, port: u16, timeout: Duration) -> Result<(), String> {
    match tokio::time::timeout(timeout, tokio::net::TcpStream::connect((host, port))).await {
        Err(_) => Err(format!(
            "probe TCP {host}:{port} timed out after {timeout:?}"
        )),
        Ok(Err(e)) => Err(format!("probe TCP {host}:{port} failed: {e}")),
        Ok(Ok(_stream)) => Ok(()), // connected: healthy; stream drops -> close
    }
}

/// Exec probe verdict (T4.8): healthy IFF the container process exited
/// 0 -- upstream `pkg/kubelet/prober` exec semantics. Pure seam so the
/// verdict is unit-testable independent of the CRI exec transport (the
/// transport itself is e2e-covered, `scripts/probe-e2e.sh` P3/P4).
pub fn exec_probe_healthy(exit_code: i32) -> bool {
    exit_code == 0
}
