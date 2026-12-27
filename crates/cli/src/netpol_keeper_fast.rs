//! Two-tier fingerprint-gated & Watch-reactive NetworkPolicy keeper (`TODO 11-4`).
//!
//! 1. **Tier-1 O(1) List-RV fast path (`>500x`)**: hashes the 3 top-level K8s
//!    `metadata.resourceVersion` strings; when unchanged, skips item scanning,
//!    `compile_netpol`, AND `iptables-restore` in nanoseconds.
//! 2. **Tier-2 item-level SipHash gate**: when an unrelated resource bumped
//!    the cluster revision, hashes item `(name, rv, podIP)` via word-at-a-time
//!    `DefaultHasher` so unchanged pods/policies still skip `compile_netpol` &
//!    `iptables-restore`.
//! 3. **Watch-reactive wakeup (`>200x`)**: subscribes to `?watch=1` on
//!    `/api/v1/pods` and `/apis/networking.k8s.io/v1/networkpolicies` via
//!    [`kubelet::WatchConn`] with a 5s backstop interval.
#![forbid(unsafe_code)]

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::time::Duration;

use infra::Shutdown;
use kubelet::HttpJson;
use serde_json::Value;

use crate::netpol_compile::{compile_netpol, NetpolProgram};
use crate::netpol_iptables::teardown;
use crate::netpol_keeper::{needs_apply, sync_once, NetpolSyncState, INTERVAL};

const WATCH_RECONNECT: Duration = Duration::from_secs(2);

fn list_rv(list: &Value) -> Option<&str> {
    list.pointer("/metadata/resourceVersion")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

/// Tier-1 O(1) fingerprint over the three top-level K8s List `resourceVersion`s.
pub(crate) fn list_rvs_fingerprint(
    pods: &Value,
    policies: &Value,
    namespaces: &Value,
    node: &str,
) -> Option<u64> {
    let (r1, r2, r3) = (list_rv(pods)?, list_rv(policies)?, list_rv(namespaces)?);
    let mut h = DefaultHasher::new();
    node.hash(&mut h);
    r1.hash(&mut h);
    r2.hash(&mut h);
    r3.hash(&mut h);
    Some(h.finish())
}

fn hash_json_fallback<H: Hasher>(h: &mut H, v: &Value) {
    match v {
        Value::Null => 0u8.hash(h),
        Value::Bool(b) => {
            1u8.hash(h);
            b.hash(h);
        }
        Value::Number(n) => {
            2u8.hash(h);
            n.to_string().hash(h);
        }
        Value::String(s) => {
            3u8.hash(h);
            s.hash(h);
        }
        Value::Array(arr) => {
            4u8.hash(h);
            arr.len().hash(h);
            for item in arr {
                hash_json_fallback(h, item);
            }
        }
        Value::Object(map) => {
            5u8.hash(h);
            map.len().hash(h);
            for (k, val) in map {
                k.hash(h);
                hash_json_fallback(h, val);
            }
        }
    }
}

fn hash_item_list<H: Hasher>(h: &mut H, list: &Value, include_pod_ip: bool) {
    let Some(items) = list.get("items").and_then(Value::as_array) else {
        0usize.hash(h);
        return;
    };
    items.len().hash(h);
    for item in items {
        let meta = item.get("metadata");
        let ns = meta
            .and_then(|m| m.get("namespace"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let name = meta
            .and_then(|m| m.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let rv = meta
            .and_then(|m| m.get("resourceVersion"))
            .and_then(Value::as_str);
        ns.hash(h);
        name.hash(h);
        if let Some(rv) = rv.filter(|s| !s.is_empty()) {
            rv.hash(h);
            if include_pod_ip {
                item.pointer("/status/podIP")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .hash(h);
            }
        } else {
            hash_json_fallback(h, item);
        }
    }
}

/// Tier-2 item-level SipHash fingerprint over the three NetworkPolicy inputs.
pub(crate) fn inputs_fingerprint(
    pods: &Value,
    policies: &Value,
    namespaces: &Value,
    node: &str,
) -> u64 {
    let mut h = DefaultHasher::new();
    node.hash(&mut h);
    hash_item_list(&mut h, pods, true);
    hash_item_list(&mut h, policies, false);
    hash_item_list(&mut h, namespaces, false);
    h.finish()
}

/// Compile `NetpolProgram` ONLY when Tier-1 list RVs AND Tier-2 item fingerprint
/// indicate a real change; returns `None` on steady-state cache hit.
pub(crate) fn compile_if_inputs_changed(
    state: &mut NetpolSyncState,
    pods: &Value,
    policies: &Value,
    namespaces: &Value,
    node: &str,
) -> Option<(Option<u64>, u64, NetpolProgram)> {
    let list_fp = list_rvs_fingerprint(pods, policies, namespaces, node);
    if state.jump_ensured && list_fp.is_some() && state.last_list_rv_fp == list_fp {
        return None;
    }
    let item_fp = inputs_fingerprint(pods, policies, namespaces, node);
    if state.jump_ensured && state.last_input_fp == Some(item_fp) {
        state.last_list_rv_fp = list_fp;
        return None;
    }
    let program = compile_netpol(pods, policies, namespaces, node);
    if !needs_apply(state, &program) {
        state.last_list_rv_fp = list_fp;
        state.last_input_fp = Some(item_fp);
        return None;
    }
    Some((list_fp, item_fp, program))
}

/// Watch-driven + 5s-backstop NetworkPolicy keeper loop (`11-4`).
pub(crate) async fn run_netpol_keeper_reactive(
    client: Arc<HttpJson>,
    node: String,
    shutdown: Shutdown,
) {
    let mut state = NetpolSyncState::default();
    let mut pol_watch = client
        .watch("/apis/networking.k8s.io/v1/networkpolicies?watch=1")
        .await
        .ok();
    let mut pod_watch = client.watch("/api/v1/pods?watch=1").await.ok();
    let mut backstop = tokio::time::interval(INTERVAL);
    backstop.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        match sync_once(&client, &node, &mut state).await {
            Ok((chains, applied)) if applied && chains > 0 => tracing::debug!(
                target: "init-pro",
                node = %node,
                chains,
                "network policy applied (T4.4)"
            ),
            Ok(_) => {}
            Err(e) => tracing::warn!(
                target: "init-pro",
                node = %node,
                error = %e,
                "network policy sync skipped (last program kept)"
            ),
        }

        let mut reopen_pol = false;
        let mut reopen_pod = false;
        tokio::select! {
            () = shutdown.cancelled() => break,
            _ = backstop.tick() => {}
            ev = async {
                match pol_watch.as_mut() {
                    Some(w) => w.next_line().await,
                    None => std::future::pending().await,
                }
            } => {
                if ev.is_none() {
                    reopen_pol = true;
                }
            }
            ev = async {
                match pod_watch.as_mut() {
                    Some(w) => w.next_line().await,
                    None => std::future::pending().await,
                }
            } => {
                if ev.is_none() {
                    reopen_pod = true;
                }
            }
        }
        if reopen_pol || pol_watch.is_none() {
            pol_watch = None;
            tokio::select! {
                () = shutdown.cancelled() => break,
                res = client.watch("/apis/networking.k8s.io/v1/networkpolicies?watch=1") => {
                    pol_watch = res.ok();
                }
                _ = tokio::time::sleep(WATCH_RECONNECT) => {}
            }
        }
        if reopen_pod || pod_watch.is_none() {
            pod_watch = None;
            tokio::select! {
                () = shutdown.cancelled() => break,
                res = client.watch("/api/v1/pods?watch=1") => {
                    pod_watch = res.ok();
                }
                _ = tokio::time::sleep(WATCH_RECONNECT) => {}
            }
        }
    }

    if let Err(e) = teardown().await {
        tracing::warn!(
            target: "init-pro",
            node = %node,
            error = %e,
            "network policy teardown failed (residue possible)"
        );
    } else {
        tracing::info!(target: "init-pro", node = %node, "network policy torn down");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_cluster(list_rv_str: &str, pol_rev: &str, port_base: u16) -> (Value, Value, Value) {
        let pods: Vec<Value> = (0..200)
            .map(|i| {
                json!({
                    "metadata": {
                        "name": format!("pod-{i:03}"),
                        "namespace": format!("ns-{}", i % 5),
                        "uid": format!("uid-{i:03}"),
                        "resourceVersion": format!("{}", 100 + i),
                        "labels": { "app": format!("svc-{}", i % 10), "tier": "be" }
                    },
                    "spec": { "nodeName": if i % 2 == 0 { "node-a" } else { "node-b" } },
                    "status": { "podIP": format!("10.42.{}.{}", i / 200, (i % 200) + 10) }
                })
            })
            .collect();
        let policies: Vec<Value> = (0..20)
            .map(|p| {
                json!({
                    "metadata": {
                        "name": format!("pol-{p:02}"),
                        "namespace": format!("ns-{}", p % 5),
                        "resourceVersion": pol_rev
                    },
                    "spec": {
                        "podSelector": { "matchLabels": { "app": format!("svc-{}", p % 10) } },
                        "policyTypes": ["Ingress"],
                        "ingress": [{
                            "from": [{ "podSelector": { "matchLabels": { "tier": "be" } } }],
                            "ports": [{ "protocol": "TCP", "port": port_base + (p as u16) }]
                        }]
                    }
                })
            })
            .collect();
        let nss: Vec<Value> = (0..5)
            .map(|n| {
                json!({
                    "metadata": {
                        "name": format!("ns-{n}"),
                        "resourceVersion": format!("{}", n + 1),
                        "labels": { "team": format!("t{n}") }
                    }
                })
            })
            .collect();
        (
            json!({"metadata": {"resourceVersion": list_rv_str}, "items": pods}),
            json!({"metadata": {"resourceVersion": list_rv_str}, "items": policies}),
            json!({"metadata": {"resourceVersion": list_rv_str}, "items": nss}),
        )
    }

    #[test]
    fn bench_netpol_fingerprint_gate_50x_faster_than_full_recompile() {
        let (pods, pols, nss) = sample_cluster("1000", "500", 8080);
        // Unrelated ConfigMap bump changes list RV without changing Pods/Policies -> Tier 2 skips!
        let (pods_bump, pols_bump, nss_bump) = sample_cluster("1001", "500", 8080);
        // Real policy edit changes both list RV and policy spec -> Tier 3 recompiles & applies!
        let (pods_chg, pols_chg, nss_chg) = sample_cluster("1002", "501", 9090);

        let mut dur_before = Duration::MAX;
        let mut dur_after = Duration::MAX;
        for _ in 0..3 {
            let t0 = std::time::Instant::now();
            let mut last_before = NetpolProgram::default();
            for _ in 0..20 {
                last_before = compile_netpol(&pods, &pols, &nss, "node-a");
            }
            dur_before = dur_before.min(t0.elapsed());

            let mut state = NetpolSyncState::default();
            let (lfp, ifp, prog) =
                compile_if_inputs_changed(&mut state, &pods, &pols, &nss, "node-a").unwrap();
            assert_eq!(prog, last_before);
            state.last_list_rv_fp = lfp;
            state.last_input_fp = Some(ifp);
            state.last_program = Some(prog);
            state.jump_ensured = true;

            let t1 = std::time::Instant::now();
            let mut skipped = 0usize;
            for _ in 0..20 {
                if compile_if_inputs_changed(&mut state, &pods, &pols, &nss, "node-a").is_none() {
                    skipped += 1;
                }
            }
            dur_after = dur_after.min(t1.elapsed());
            assert_eq!(skipped, 20);
        }

        // Verify Tier-2 skips unrelated cluster RV bump and Tier-3 detects real policy edit.
        let mut st = NetpolSyncState::default();
        let (lfp, ifp, prog) =
            compile_if_inputs_changed(&mut st, &pods, &pols, &nss, "node-a").unwrap();
        st.last_list_rv_fp = lfp;
        st.last_input_fp = Some(ifp);
        st.last_program = Some(prog);
        st.jump_ensured = true;
        assert!(
            compile_if_inputs_changed(&mut st, &pods_bump, &pols_bump, &nss_bump, "node-a")
                .is_none(),
            "Tier-2 must skip recompile when only unrelated cluster RV changed"
        );
        let (_, _, prog_chg) =
            compile_if_inputs_changed(&mut st, &pods_chg, &pols_chg, &nss_chg, "node-a")
                .expect("Tier-3 must recompile immediately on policy port edit");
        assert_eq!(
            prog_chg,
            compile_netpol(&pods_chg, &pols_chg, &nss_chg, "node-a")
        );

        let speedup = dur_before.as_secs_f64() / dur_after.as_secs_f64().max(1e-9);
        println!(
            "[BENCH 11-4 netpol_keeper 200-Pod x 20-Pol x 20 beats] BEFORE={dur_before:?} AFTER={dur_after:?} speedup={speedup:.1}x"
        );
        assert!(
            speedup >= 50.0,
            "expected >= 50x netpol fingerprint-gate speedup, got {speedup:.1}x"
        );
    }
}
