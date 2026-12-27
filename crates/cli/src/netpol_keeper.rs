//! Node-side NetworkPolicy enforcement keeper (TODO **T4.4**, decision
//! **Q64**; hardened in `10-3`): fetches cluster lists concurrently, skips
//! redundant `iptables-restore` when the compiled [`NetpolProgram`] is
//! unchanged, and tears down all `INIT-PRO-NPOL-*` chains cleanly on exit.
#![forbid(unsafe_code)]

use std::sync::Arc;
use std::time::Duration;

use infra::Shutdown;
use kubelet::HttpJson;
use serde_json::Value;

use crate::netpol_compile::NetpolProgram;
use crate::netpol_iptables::{apply_program, ensure_dispatch_jump};

/// Resync backstop interval (k3s/kube-proxy-class order of magnitude).
pub(crate) const INTERVAL: Duration = Duration::from_secs(5);

/// Steady-state cache preventing redundant `iptables-restore` calls when the
/// compiled rule program has not changed (`10-3`).
#[derive(Debug, Default, Clone)]
pub(crate) struct NetpolSyncState {
    pub(crate) last_program: Option<NetpolProgram>,
    pub(crate) jump_ensured: bool,
    pub(crate) last_list_rv_fp: Option<u64>,
    pub(crate) last_input_fp: Option<u64>,
}

/// True when `program` differs from the last successfully applied program
/// (or the dispatch jump was not yet confirmed).
pub(crate) fn needs_apply(state: &NetpolSyncState, program: &NetpolProgram) -> bool {
    !state.jump_ensured || state.last_program.as_ref() != Some(program)
}

/// Spawn the keeper; the returned handle is drained by `run_supervised`
/// after flanneld (teardown must complete before process exit, NP4).
pub(crate) fn spawn_netpol_keeper(
    data_dir: &std::path::Path,
    api_url: &str,
    node_name: &str,
    token: Option<&str>,
    shutdown: Shutdown,
) -> Option<tokio::task::JoinHandle<()>> {
    let client = match HttpJson::parse_for_agent(api_url, Some(data_dir), None) {
        Ok(c) => Arc::new(c.with_token(token.map(str::to_string))),
        Err(e) => {
            tracing::warn!(target: "init-pro", error = %e, "netpol keeper: bad api url");
            return None;
        }
    };
    let node = node_name.to_string();
    Some(tokio::spawn(
        crate::netpol_keeper_fast::run_netpol_keeper_reactive(client, node, shutdown),
    ))
}

/// Fetch the three cluster lists concurrently (`tokio::try_join!`).
pub(crate) async fn fetch_cluster_inputs(
    client: &HttpJson,
) -> Result<(Value, Value, Value), String> {
    tokio::try_join!(
        get_list(client, "/api/v1/pods"),
        get_list(client, "/apis/networking.k8s.io/v1/networkpolicies"),
        get_list(client, "/api/v1/namespaces"),
    )
}

/// One resync pass: fetch concurrently, compile, skip `iptables-restore` if
/// unchanged, otherwise apply atomically and confirm the `FORWARD` jump.
/// Returns `(chain_count, applied)`.
pub(crate) async fn sync_once(
    client: &HttpJson,
    node: &str,
    state: &mut NetpolSyncState,
) -> Result<(usize, bool), String> {
    let (pods, policies, namespaces) = fetch_cluster_inputs(client).await?;
    let Some((list_fp, fp, program)) = crate::netpol_keeper_fast::compile_if_inputs_changed(
        state,
        &pods,
        &policies,
        &namespaces,
        node,
    ) else {
        let chains = state.last_program.as_ref().map_or(0, |p| p.chains.len());
        return Ok((chains, false));
    };
    let chains = program.chains.len();
    if let Err(e) = apply_program(&program).await {
        state.jump_ensured = false;
        return Err(format!("iptables-restore: {e}"));
    }
    if let Err(e) = ensure_dispatch_jump().await {
        state.jump_ensured = false;
        return Err(format!("dispatch jump: {e}"));
    }
    state.last_list_rv_fp = list_fp;
    state.last_input_fp = Some(fp);
    state.last_program = Some(program);
    state.jump_ensured = true;
    Ok((chains, true))
}

/// GET a list path, requiring HTTP 200 and an `items` array.
async fn get_list(client: &HttpJson, path: &str) -> Result<Value, String> {
    let (status, body) = client
        .get_json(path)
        .await
        .map_err(|e| format!("GET {path}: {e}"))?;
    if status != 200 {
        return Err(format!("GET {path}: status {status}"));
    }
    if body.get("items").and_then(Value::as_array).is_none() {
        return Err(format!("GET {path}: malformed list body"));
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::netpol_compile::compile_netpol;
    use serde_json::json;

    #[test]
    fn unchanged_program_skips_redundant_iptables_apply() {
        let pods = json!({"items": []});
        let pols = json!({"items": []});
        let nss = json!({"items": []});
        let p1 = compile_netpol(&pods, &pols, &nss, "node-a");

        let mut st = NetpolSyncState::default();
        assert!(needs_apply(&st, &p1), "initial apply must run");
        st.last_program = Some(p1.clone());
        st.jump_ensured = true;
        assert!(
            !needs_apply(&st, &p1),
            "identical program must skip redundant iptables-restore"
        );

        let mut p2 = p1.clone();
        p2.chains.insert(
            "INIT-PRO-NPOL-I000000000001".into(),
            vec!["-j REJECT".into()],
        );
        assert!(needs_apply(&st, &p2), "changed program must trigger apply");

        st.jump_ensured = false;
        assert!(
            needs_apply(&st, &p1),
            "unconfirmed jump must re-apply even on identical program"
        );
    }
}
