//! Fatal conflict rules + `--disable` validation (Q9 matrix Table B, A4).
//!
//! Ported verbatim from k3s `pkg/cli/server/server.go:245-265` (server
//! conflicts), `pkg/cli/cmds/stage.go:9` (`DisableItems`), and
//! `pkg/cli/agent/agent.go:83-87` (agent token/server). Each violation exits
//! non-zero with the k3s-parity message.

use crate::cmd::{AgentCmd, ServerCmd};

/// `DisableItems` whitelist (`pkg/cli/cmds/stage.go:9`).
pub const DISABLE_ITEMS: &[&str] = &[
    "coredns",
    "servicelb",
    "traefik",
    "local-storage",
    "metrics-server",
    "runtimes",
];

/// A fatal conflict carrying the k3s-parity message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fatal(pub String);

/// Validate `server` flags against the fatal rules.
///
/// `seen_noop` is the accept-no-op-warn set from the strip filter — needed
/// because `--cluster-reset-restore-path` and `--cluster-reset` are no-op
/// flags (stripped before clap), yet their mutual rule is fatal (Table B).
pub fn validate_server(cmd: &ServerCmd, seen_noop: &[String]) -> Result<(), Fatal> {
    // Rule: --cluster-reset-restore-path requires --cluster-reset
    // (both no-op; detected via the strip set).
    if seen_noop.iter().any(|s| s == "cluster-reset-restore-path")
        && !seen_noop.iter().any(|s| s == "cluster-reset")
    {
        return Err(Fatal(
            "invalid flag use; --cluster-reset required with --cluster-reset-restore-path"
                .to_string(),
        ));
    }

    // Rule: --disable-etcd requires --server
    if cmd.disable_etcd && cmd.shared.server.is_none() {
        return Err(Fatal(
            "invalid flag use; --server is required with --disable-etcd".to_string(),
        ));
    }

    // Rule: --disable-apiserver conflicts --datastore-endpoint
    if cmd.disable_apiserver && cmd.datastore_endpoint.is_some() {
        return Err(Fatal(
            "invalid flag use; cannot use --disable-apiserver with --datastore-endpoint"
                .to_string(),
        ));
    }

    // Rule: --disable-rdb conflicts --datastore-endpoint rdb-cluster://
    if cmd.rdb.disable_rdb
        && cmd
            .datastore_endpoint
            .as_deref()
            .is_some_and(|d| d.trim().starts_with("rdb-cluster://"))
    {
        return Err(Fatal(
            "invalid flag use; cannot use --disable-rdb with --datastore-endpoint rdb-cluster://"
                .to_string(),
        ));
    }

    // Rule: --disable-etcd conflicts --datastore-endpoint
    if cmd.disable_etcd && cmd.datastore_endpoint.is_some() {
        return Err(Fatal(
            "invalid flag use; cannot use --disable-etcd with --datastore-endpoint".to_string(),
        ));
    }

    // Rule: --ingress-listen conflicts --disable-kube-proxy (T5.5 S41
    // slice: the Ingress gateway rides the nodePort service-plane thread,
    // so turning the plane off would silently drop the flag).
    if cmd.ingress_listen.is_some() && cmd.disable_kube_proxy {
        return Err(Fatal(
            "invalid flag use; cannot use --ingress-listen with --disable-kube-proxy".to_string(),
        ));
    }
    if cmd.ingress_tls_listen.is_some() && cmd.disable_kube_proxy {
        return Err(Fatal(
            "invalid flag use; cannot use --ingress-tls-listen with --disable-kube-proxy"
                .to_string(),
        ));
    }
    if cmd.ingress_tls_listen.is_some() && cmd.ingress_listen.is_none() {
        return Err(Fatal(
            "invalid flag use; --ingress-tls-listen requires --ingress-listen".to_string(),
        ));
    }

    // Rule: unknown --disable token
    for item in &cmd.disable {
        if !DISABLE_ITEMS.contains(&item.as_str()) {
            return Err(Fatal(format!("unknown disable item `{item}`")));
        }
    }

    Ok(())
}

/// Validate `agent` flags: `--token` and `--server` are required (Table B).
pub fn validate_agent(cmd: &AgentCmd) -> Result<(), Fatal> {
    if cmd.shared.token.is_none() {
        return Err(Fatal("--token is required".to_string()));
    }
    if cmd.shared.server.is_none() {
        return Err(Fatal("--server is required".to_string()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::WiredShared;

    fn shared() -> WiredShared {
        WiredShared {
            config: None,
            token: None,
            server: None,
            prefer_bundled_bin: false,
            container_engine: "containerd".to_string(),
            llm_router_listen: None,
        }
    }

    fn srv(shared: WiredShared) -> ServerCmd {
        ServerCmd {
            shared,
            rdb: crate::cmd::RdbFlags::default(),
            bind_address: "127.0.0.1".to_string(),
            https_listen_port: 6443,
            disable: vec![],
            disable_etcd: false,
            disable_apiserver: false,
            disable_agent: false,
            disable_controller_manager: false,
            disable_scheduler: false,
            kube_scheduler_arg: vec![],
            disable_cloud_controller: false,
            disable_kube_proxy: false,
            ingress_listen: None,
            ingress_tls_listen: None,
            ingress_tls_san: vec![],
            disable_network_policy: false,
            disable_helm_controller: false,
            datastore_endpoint: None,
            cluster_init: false,
            cluster_cidr: "10.42.0.0/16".to_string(),
            service_cidr: "10.43.0.0/16".to_string(),
            anyhome_addr: "127.0.0.1:11111".to_string(),
            disable_anyhome: false,
            registry_addr: "127.0.0.1:15000".to_string(),
            disable_registry: false,
            registry_tag_retention: 10,
            registry_keep_tag: vec![],
            disable_pipeline: false,
            pipeline_dir: None,
            token_file: None,
            tls_san: vec![],
            write_kubeconfig: None,
        }
    }

    fn agent(shared: WiredShared) -> AgentCmd {
        AgentCmd {
            shared,
            rdb: crate::cmd::RdbFlags::default(),
            node_name: None,
            node_ip: Some("127.0.0.1".to_string()),
            kubelet_port: 10250,
            cluster_cidr: "10.42.0.0/16".to_string(),
            flannel_backend: None,
            flannel_iface: None,
            flannel_conf: None,
            disable_agent_exec: false,
            anyhome_addr: "127.0.0.1:11111".to_string(),
            registry_addr: "127.0.0.1:15000".to_string(),
            builtin_image_quota: 0,
            builtin_rootfs: "host".to_string(),
            gpu_inventory: "auto".to_string(),
            // T4.4 (Q64): default-on enforcement; tests opt out explicitly.
            disable_network_policy: false,
            agent_require_sandbox: false,
            // T4.5 (Q65): default-on reverse relay tunnel.
            disable_proxy_tunnel: false,
        }
    }

    #[test]
    fn disable_whitelist_accepts_known_tokens() {
        let mut s = srv(shared());
        s.disable = DISABLE_ITEMS.iter().map(|s| s.to_string()).collect();
        assert!(validate_server(&s, &[]).is_ok());
    }

    #[test]
    fn disable_unknown_token_is_fatal() {
        let mut s = srv(shared());
        s.disable = vec!["foo".to_string()];
        let err = validate_server(&s, &[]).unwrap_err();
        assert_eq!(err.0, "unknown disable item `foo`");
    }

    #[test]
    fn disable_unknown_among_known_is_fatal() {
        let mut s = srv(shared());
        s.disable = vec!["coredns".to_string(), "bar".to_string()];
        assert!(validate_server(&s, &[]).is_err());
    }

    #[test]
    fn cluster_reset_restore_path_needs_cluster_reset() {
        let s = srv(shared());
        let seen = vec!["cluster-reset-restore-path".to_string()];
        let err = validate_server(&s, &seen).unwrap_err();
        assert!(err.0.contains("--cluster-reset required"));
    }

    #[test]
    fn cluster_reset_restore_path_ok_with_cluster_reset() {
        let s = srv(shared());
        let seen = vec![
            "cluster-reset-restore-path".to_string(),
            "cluster-reset".to_string(),
        ];
        assert!(validate_server(&s, &seen).is_ok());
    }

    #[test]
    fn disable_etcd_needs_server() {
        let mut s = srv(shared());
        s.disable_etcd = true;
        let err = validate_server(&s, &[]).unwrap_err();
        assert!(err.0.contains("--server is required with --disable-etcd"));
    }

    #[test]
    fn disable_etcd_with_server_ok() {
        let mut sh = shared();
        sh.server = Some("https://x".to_string());
        let mut s = srv(sh);
        s.disable_etcd = true;
        assert!(validate_server(&s, &[]).is_ok());
    }

    #[test]
    fn ingress_listen_conflicts_disable_kube_proxy() {
        let mut s = srv(shared());
        s.ingress_listen = Some("0.0.0.0:80".to_string());
        assert!(validate_server(&s, &[]).is_ok(), "flag alone is valid");
        s.disable_kube_proxy = true;
        let err = validate_server(&s, &[]).unwrap_err();
        assert!(err
            .0
            .contains("cannot use --ingress-listen with --disable-kube-proxy"));
    }

    #[test]
    fn disable_apiserver_conflicts_datastore_endpoint() {
        let mut s = srv(shared());
        s.disable_apiserver = true;
        s.datastore_endpoint = Some("mysql://x".to_string());
        let err = validate_server(&s, &[]).unwrap_err();
        assert!(err
            .0
            .contains("cannot use --disable-apiserver with --datastore-endpoint"));
    }

    #[test]
    fn disable_etcd_conflicts_datastore_endpoint() {
        let mut sh = shared();
        sh.server = Some("https://x".to_string());
        let mut s = srv(sh);
        s.disable_etcd = true;
        s.datastore_endpoint = Some("mysql://x".to_string());
        let err = validate_server(&s, &[]).unwrap_err();
        assert!(err
            .0
            .contains("cannot use --disable-etcd with --datastore-endpoint"));
    }

    #[test]
    fn clean_server_validates() {
        let mut s = srv(shared());
        s.disable = vec!["traefik".to_string()];
        assert!(validate_server(&s, &[]).is_ok());
    }

    // ---- agent rules ----

    #[test]
    fn agent_requires_token() {
        let a = agent(shared());
        let err = validate_agent(&a).unwrap_err();
        assert_eq!(err.0, "--token is required");
    }

    #[test]
    fn agent_requires_server() {
        let mut sh = shared();
        sh.token = Some("t".to_string());
        let a = agent(sh);
        let err = validate_agent(&a).unwrap_err();
        assert_eq!(err.0, "--server is required");
    }

    #[test]
    fn agent_with_token_and_server_ok() {
        let mut sh = shared();
        sh.token = Some("t".to_string());
        sh.server = Some("https://x".to_string());
        let a = agent(sh);
        assert!(validate_agent(&a).is_ok());
    }

    #[test]
    fn disable_items_exact_set() {
        // Guards against drift from the k3s whitelist.
        assert_eq!(
            DISABLE_ITEMS,
            &[
                "coredns",
                "servicelb",
                "traefik",
                "local-storage",
                "metrics-server",
                "runtimes"
            ]
        );
    }
}
