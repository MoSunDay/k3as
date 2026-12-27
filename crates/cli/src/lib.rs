//! The `init-pro` CLI surface (TODO **T0.4** lays out full k3s parity; this is
//! the Phase 1 spine that routes the top-level + forced subcommands).
//!
//! Two entry points:
//! - [`run`] — drive from the real `std::env::args()`.
//! - [`run_forced`] — used by the multicall dispatcher when a symlinked alias
//!   (`server`, `agent`, ...) selects a known init-pro subcommand.

#![forbid(unsafe_code)]

mod anyhome;
mod anyhome_keeper;
mod anyhome_keeper_fast;
#[cfg(test)]
mod anyhome_tests;
mod cmd;
mod config_scan;
pub mod discovery;
mod engine_probe;
mod flags;
mod flannel;
mod flannel_keeper;
mod kubeconfig_write;
mod llm_runtime;
mod netpol_cidr;
mod netpol_compile;
#[cfg(test)] // T4.4 (Q64) pure compile cases (file size limit)
mod netpol_compile_tests;
mod netpol_iptables;
mod netpol_keeper;
mod netpol_keeper_fast;
mod rdb_agent;
mod rdb_cmd;
mod rdb_keeper;
mod rdb_plane;
mod runtime;
mod runtime_server;
mod stage;
mod stage_cmd;
mod storage_dsn;
mod tunnel_dialer;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{CommandFactory, Parser, Subcommand};
use common::embed::EmbeddedManifest;

#[derive(Parser, Debug)]
#[command(
    name = "init-pro",
    bin_name = "init-pro",
    version = common::version(),
    about = "A single-binary, k3s-compatible Kubernetes distribution with a built-in Router (openrusty h2c data plane, Q32)",
    long_about = None,
    after_help = "Multicall passthrough subcommands (also available as symlinks):\n  kubectl   Run the built-in Kubernetes CLI (get, apply, delete, describe, logs, exec, rollout)\n  rdb       Inspect and manage the embedded distributed RDB cluster (status, nodes, health)\n  crictl    Run the staged CRI CLI against the node containerd socket\n  ctr       Run the staged containerd CLI against the node containerd socket\n  flannel   Run the embedded flannel CNI meta-plugin\n  engine    Run the built-in single-threaded clone3 container engine",
    propagate_version = true,
)]
pub struct Cli {
    /// Data directory (k3s `-d` / `--data-dir` parity).
    #[arg(short = 'd', long = "data-dir", global = true, value_name = "DIR")]
    pub data_dir: Option<PathBuf>,

    /// Turn on debug logging (k3s `--debug` parity).
    #[arg(long = "debug", global = true)]
    pub debug: bool,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Run the control-plane server.
    Server(cmd::ServerCmd),
    /// Run the node agent.
    Agent(cmd::AgentCmd),
    /// Stage bundled peer binaries to the data dir.
    Stage {
        /// List the embedded manifest + hashes without writing anything.
        #[arg(long = "dry-run")]
        dry_run: bool,
    },
}

/// Drive the embedded distributed RDB management CLI (`init-pro rdb ...`).
pub fn run_rdb(args: &[String]) -> ExitCode {
    rdb_cmd::run_rdb(args)
}

/// Drive the CLI from the real process args.
pub fn run(manifest: &EmbeddedManifest) -> ExitCode {
    run_from(std::env::args(), manifest)
}

/// Drive the CLI as if the given subcommand were selected (multicall forced).
pub fn run_forced(subcmd: &str, extra: &[String], manifest: &EmbeddedManifest) -> ExitCode {
    let prog = std::env::args()
        .next()
        .unwrap_or_else(|| "init-pro".to_string());
    let argv = std::iter::once(prog)
        .chain(std::iter::once(subcmd.to_string()))
        .chain(extra.iter().cloned());
    run_from(argv, manifest)
}

fn run_from<I, S>(argv: I, manifest: &EmbeddedManifest) -> ExitCode
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    // Collect into Vec<String> so clap can consume it.
    let argv: Vec<String> = argv.into_iter().map(Into::into).collect();

    // Pre-clap strip of accept-no-op-warn flags (Q9, A3): removes the ~108
    // no-op flags (and their values) so clap only sees the 17 wired flags.
    let strip = flags::strip_noop(&argv);

    // Pre-clap config-file pre-scan (Q8): surface --config/-c without clap.
    let cli_config = config_scan::pre_scan_config(&strip.argv);

    let cli = match Cli::try_parse_from(strip.argv) {
        Ok(c) => c,
        Err(e) => {
            // `--help` / `--version` come through here and exit with the right code.
            e.exit();
        }
    };

    // Fatal conflict validation (Table B, A4): exit non-zero with the
    // k3s-parity message BEFORE logging/resolve so a fatal is clean.
    match &cli.command {
        Some(Command::Server(svc)) => {
            if let Err(flags::conflicts::Fatal(msg)) =
                flags::conflicts::validate_server(svc, &strip.seen)
            {
                eprintln!("{msg}");
                return ExitCode::FAILURE;
            }
        }
        Some(Command::Agent(ag)) => {
            if let Err(flags::conflicts::Fatal(msg)) = flags::conflicts::validate_agent(ag) {
                eprintln!("{msg}");
                return ExitCode::FAILURE;
            }
        }
        _ => {}
    }

    infra::logging::init(cli.debug);
    flags::warn_noops(&strip.seen);
    let cfg = infra::Config::resolve(
        cli.data_dir.as_deref(),
        Some(cli.debug),
        cli_config.as_deref(),
    );
    tracing::debug!(target: "init-pro", data_dir = ?cfg.data_dir, is_debug = cfg.debug, "config resolved");

    match cli.command {
        Some(Command::Server(svc)) => {
            tracing::debug!(target: "init-pro", "server flags captured: {:?}", svc);
            match format!("{}:{}", svc.bind_address, svc.https_listen_port)
                .parse::<std::net::SocketAddr>()
            {
                Ok(addr) => {
                    // T8.3 (Q56): the embedded CI/CD pipeline plane is
                    // default-on (like anyhome/registry); `--disable-pipeline`
                    // leaves it fully off (no workers, no enqueues). The
                    // docker CLI comes from INIT_PRO_DOCKER (archive-mode
                    // builds need no docker at all).
                    let pipeline = (!svc.disable_pipeline).then(|| controllers::PipelineConfig {
                        registry_addr: svc.registry_addr.clone(),
                        scratch_dir: svc
                            .pipeline_dir
                            .clone()
                            .unwrap_or_else(|| cfg.data_dir.join("pipeline")),
                        docker_bin: std::env::var("INIT_PRO_DOCKER")
                            .unwrap_or_else(|_| "docker".to_string()),
                        default_timeout_seconds: 900,
                        max_image_bytes: pipeline_max_image_bytes(),
                    });
                    // T4.4 (Q64): the server's `--disable-network-policy`
                    // is accept-noop-warn — enforcement lives on the agent
                    // (node-side iptables keeper); this WARN is the "warn".
                    if svc.disable_network_policy {
                        tracing::warn!(
                            target: "init-pro",
                            "server --disable-network-policy is a no-op: NetworkPolicy enforcement is node-side; set the agent flag instead (Q64)"
                        );
                    }
                    // T5.5 S41 slice (Q32): `--ingress-listen` must parse as
                    // a socket address; malformed input is fatal (the
                    // --bind-address precedent).
                    let ingress_listen = match svc.ingress_listen.as_deref() {
                        None => None,
                        Some(raw) => match raw.parse::<std::net::SocketAddr>() {
                            Ok(listen) => Some(listen),
                            Err(e) => {
                                eprintln!("init-pro server: invalid --ingress-listen ({raw}): {e}");
                                return ExitCode::FAILURE;
                            }
                        },
                    };
                    let ingress_tls_listen = match svc.ingress_tls_listen.as_deref() {
                        None => None,
                        Some(raw) => match raw.parse::<std::net::SocketAddr>() {
                            Ok(listen) => Some(listen),
                            Err(e) => {
                                eprintln!(
                                    "init-pro server: invalid --ingress-tls-listen ({raw}): {e}"
                                );
                                return ExitCode::FAILURE;
                            }
                        },
                    };
                    let llm_router_listen = match svc.shared.llm_router_listen.as_deref() {
                        None => None,
                        Some(raw) => match raw.parse::<std::net::SocketAddr>() {
                            Ok(listen) => Some(listen),
                            Err(e) => {
                                eprintln!(
                                    "init-pro server: invalid --llm-router-listen ({raw}): {e}"
                                );
                                return ExitCode::FAILURE;
                            }
                        },
                    };
                    runtime::run_server(
                        cfg,
                        runtime::ServerBind {
                            addr,
                            ingress_listen,
                            ingress_tls_listen,
                            ingress_tls_san: svc.ingress_tls_san.clone(),
                            llm_router_listen,
                            disable_apiserver: svc.disable_apiserver,
                            disable_controllers: svc.disable_controller_manager,
                            disable_scheduler: svc.disable_scheduler,
                            disable_kube_proxy: svc.disable_kube_proxy,
                            // Q41: `--disable servicelb` (DisableItems whitelist, A4).
                            disable_servicelb: svc.disable.iter().any(|d| d == "servicelb"),
                            // T1.3a (Q47): auth + TLS opt-ins.
                            token_file: svc.token_file.clone(),
                            tls_san: svc.tls_san.clone(),
                            write_kubeconfig: svc.write_kubeconfig.clone(),
                            rdb: svc.rdb.clone(),
                            scheduler_args: svc.kube_scheduler_arg.clone(),
                            datastore_endpoint: svc.datastore_endpoint.clone(),
                            cluster_cidr: svc.cluster_cidr.clone(),
                            // T4.3 Scope C (Q44): Service clusterIP range.
                            service_cidr: svc.service_cidr.clone(),
                            // T-anyhome (Q36): None = --disable-anyhome.
                            anyhome: crate::anyhome::anyhome_endpoint(
                                svc.disable_anyhome,
                                &svc.anyhome_addr,
                            ),
                            // T6.3 (Q40): None = --disable-registry.
                            registry: (!svc.disable_registry).then(|| runtime::RegistryBind {
                                addr: svc.registry_addr.clone(),
                                cfg: registry::RegistryConfig {
                                    retain: svc.registry_tag_retention,
                                    keep_extra: svc.registry_keep_tag.clone(),
                                },
                            }),
                            // T8.3 (Q56): None = --disable-pipeline.
                            pipeline,
                        },
                    )
                }
                Err(e) => {
                    eprintln!(
                        "init-pro server: invalid --bind-address/--https-listen-port ({}:{}): {e}",
                        svc.bind_address, svc.https_listen_port
                    );
                    ExitCode::FAILURE
                }
            }
        }
        Some(Command::Agent(ag)) => {
            tracing::debug!(target: "init-pro", "agent flags captured: {:?}", ag);
            // T7.7 (Q63): the node-level mandate rides the same env knob
            // the sandbox plane reads (`SandboxNodeConfig::from_env`), so
            // the flag and the env stay one source of truth.
            if ag.agent_require_sandbox {
                std::env::set_var("INIT_PRO_AGENT_REQUIRE_SANDBOX", "1");
            }
            let llm_router_listen = match ag.shared.llm_router_listen.as_deref() {
                None => None,
                Some(raw) => match raw.parse::<std::net::SocketAddr>() {
                    Ok(listen) => Some(listen),
                    Err(e) => {
                        eprintln!("init-pro agent: invalid --llm-router-listen ({raw}): {e}");
                        return ExitCode::FAILURE;
                    }
                },
            };
            runtime::run_agent(
                cfg,
                ag.shared.server.clone(),
                ag.node_name.clone(),
                ag.node_ip.clone(),
                ag.kubelet_port,
                crate::flannel::FlannelNet {
                    cluster_cidr: Some(ag.cluster_cidr.clone()),
                    backend: ag.flannel_backend.clone(),
                    iface: ag.flannel_iface.clone(),
                    conf: ag.flannel_conf.clone(),
                },
                // T4.12 (Q49/Q51): builtin = run the node on the built-in
                // engine after the boot probe; anything else = containerd.
                ag.shared.container_engine.clone(),
                // T7.1 Phase B (Q37): Some(addr) enables the node-side
                // Agent execution loop (`--disable-agent-exec` disables it).
                // An EMPTY addr keeps the loop on with the node-local
                // workspace fallback (no NFS); only the flag's absence of a
                // value is a mount address, never a loop switch.
                (!ag.disable_agent_exec).then(|| ag.anyhome_addr.clone()),
                // T4.13 M2 (Q54): the default registry the built-in engine
                // pulls host-less image references from.
                ag.registry_addr.clone(),
                // T4.13 M5 (Q53): soft builtin image-store quota (0 = off).
                ag.builtin_image_quota,
                // T4.14 (Q55): rootfs source for the built-in engine.
                ag.builtin_rootfs,
                // T7.2 (Q61): whole-GPU inventory source (auto|none|
                // fake:<resource>:<count>) — parsed fail-fast in run_agent.
                ag.gpu_inventory,
                // T1.3a (Q47 P3): bearer token the node-side loops
                // present to a token-file-authenticated apiserver.
                ag.shared.token.clone(),
                // T4.4 (Q64): default-on NetworkPolicy enforcement
                // (`--disable-network-policy` opts the node out).
                !ag.disable_network_policy,
                // T4.5 (Q65): default-on reverse relay tunnel
                // (`--disable-proxy-tunnel` opts the node out).
                !ag.disable_proxy_tunnel,
                llm_router_listen,
                ag.rdb.clone(),
            )
        }
        Some(Command::Stage { dry_run }) => stage_cmd::run_stage(cfg, dry_run, manifest),
        None => {
            // `init-pro` with no subcommand: print help to stdout, exit 0
            // (k3s prints usage; we keep it success so the contract is friendly).
            let _ = Cli::command().print_long_help();
            println!();
            ExitCode::SUCCESS
        }
    }
}

/// A1: `INIT_PRO_PIPELINE_MAX_IMAGE_BYTES` bounds the decoded size of a
/// `docker save` archive the pipeline imports (default 8 GiB; malformed
/// values fall back to the default with a warning).
fn pipeline_max_image_bytes() -> u64 {
    const DEFAULT: u64 = 8 * 1024 * 1024 * 1024;
    match std::env::var("INIT_PRO_PIPELINE_MAX_IMAGE_BYTES") {
        Ok(raw) => match raw.trim().parse::<u64>() {
            Ok(n) if n > 0 => n,
            _ => {
                tracing::warn!(
                    target: "init-pro",
                    value = %raw,
                    "INIT_PRO_PIPELINE_MAX_IMAGE_BYTES is not a positive integer; using the default"
                );
                DEFAULT
            }
        },
        Err(_) => DEFAULT,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    /// Global wired flags appear at the top level; subcommand-scoped wired
    /// flags appear in the subcommand help (Table A scope correctness).
    #[test]
    fn wired_flags_appear_in_help_surface() {
        let mut cmd = Cli::command();

        // Globals (--data-dir/--debug) are top-level options.
        let root_help = cmd.render_help().to_string();
        for flag in ["--data-dir", "--debug"] {
            assert!(root_help.contains(flag), "root help missing global {flag}");
        }

        // Server-scoped + shared wired flags appear in `server --help`.
        let mut server = cmd
            .find_subcommand("server")
            .expect("server subcommand exists")
            .clone();
        let server_help = server.render_help().to_string();
        for flag in [
            "--config",
            "--disable",
            "--disable-etcd",
            "--disable-apiserver",
            "--disable-agent",
            "--disable-controller-manager",
            "--disable-scheduler",
            "--disable-cloud-controller",
            "--disable-kube-proxy",
            "--ingress-listen",
            "--ingress-tls-listen",
            "--ingress-tls-san",
            "--llm-router-listen",
            "--disable-network-policy",
            "--disable-helm-controller",
            "--datastore-endpoint",
            "--prefer-bundled-bin",
            "--token",
            "--server",
            "--cluster-init",
        ] {
            assert!(
                server_help.contains(flag),
                "server --help missing wired flag {flag}"
            );
        }

        // Shared (S+A) wired flags appear in `agent --help`.
        let mut agent = cmd
            .find_subcommand("agent")
            .expect("agent subcommand exists")
            .clone();
        let agent_help = agent.render_help().to_string();
        for flag in [
            "--config",
            "--token",
            "--server",
            "--prefer-bundled-bin",
            "--node-name",
            "--node-ip",
            "--kubelet-port",
            "--llm-router-listen",
        ] {
            assert!(
                agent_help.contains(flag),
                "agent --help missing wired flag {flag}"
            );
        }
        // T4.2 Scope C (Q31): the new listener flags are advertised too.
        for flag in ["--node-ip", "--kubelet-port"] {
            assert!(
                agent_help.contains(flag),
                "agent --help missing wired flag {flag}"
            );
        }
    }

    /// T4.2 Scope C (Q31): `--node-ip`/`--kubelet-port` parse on `agent`
    /// with defaults, and an explicit override wins (proves the strip filter
    /// no longer eats them pre-clap).
    #[test]
    fn agent_accepts_node_ip_and_kubelet_port() {
        let parsed = |args: &[&str]| {
            Cli::try_parse_from(std::iter::once("init-pro").chain(args.iter().copied()))
                .expect("agent flags accepted")
        };
        match parsed(&["agent", "--server", "http://s", "--token", "t"]).command {
            Some(Command::Agent(ag)) => {
                // T4.5 (Q65): unset --node-ip means auto-detect at boot
                // (no clap default_value anymore).
                assert_eq!(ag.node_ip, None);
                assert_eq!(ag.kubelet_port, 10250);
                assert!(!ag.disable_proxy_tunnel);
            }
            _ => panic!("expected Agent"),
        }
        match parsed(&[
            "agent",
            "--server",
            "http://s",
            "--token",
            "t",
            "--node-ip",
            "10.0.0.7",
            "--kubelet-port",
            "10251",
        ])
        .command
        {
            Some(Command::Agent(ag)) => {
                assert_eq!(ag.node_ip.as_deref(), Some("10.0.0.7"));
                assert_eq!(ag.kubelet_port, 10251);
            }
            _ => panic!("expected Agent"),
        }
    }

    /// Server-only flags must NOT appear in `agent --help` (scope
    /// correctness). T4.4 (Q64) note: `--disable-network-policy` left
    /// this list — the flag is agent-WIRED now (the node-side iptables
    /// keeper); the server copy stays accept-noop-warn (enforcement is
    /// a node concern, k3s `--disable-network-policy` parity).
    #[test]
    fn agent_help_excludes_server_only_flags() {
        let cmd = Cli::command();
        let mut agent = cmd.find_subcommand("agent").expect("agent exists").clone();
        let help = agent.render_help().to_string();
        for flag in ["--cluster-init", "--datastore-endpoint"] {
            assert!(
                !help.contains(flag),
                "agent --help should not list server-only flag {flag}"
            );
        }
    }

    /// T-anyhome (Q36): `--anyhome-addr`/`--disable-anyhome` are init-pro
    /// (not k3s) flags, so they must NOT be in the T0.4 noop-strip table --
    /// this parse proves they survive `strip_noop` and reach clap end-to-end
    /// (a registration mistake would silently drop them from argv).
    #[test]
    fn anyhome_flags_survive_noop_strip_and_parse() {
        let cli = Cli::try_parse_from([
            "init-pro",
            "server",
            "--anyhome-addr",
            "127.0.0.1:11111",
            "--disable-anyhome",
        ])
        .expect("anyhome flags accepted");
        match cli.command {
            Some(Command::Server(s)) => {
                assert_eq!(s.anyhome_addr, "127.0.0.1:11111");
                assert!(s.disable_anyhome);
                // The wired endpoint honors the disable flag.
                assert_eq!(
                    crate::anyhome::anyhome_endpoint(s.disable_anyhome, &s.anyhome_addr),
                    None
                );
            }
            _ => panic!("expected Server"),
        }
    }

    /// T6.3 (Q40): `--registry-addr`/`--disable-registry`/
    /// `--registry-tag-retention`/`--registry-keep-tag` are init-pro (not
    /// k3s) flags, so they must NOT be in the T0.4 noop-strip table -- this
    /// parse proves they survive `strip_noop` and reach clap end-to-end
    /// (a registration mistake would silently drop them from argv).
    #[test]
    fn registry_flags_survive_noop_strip_and_parse() {
        let cli = Cli::try_parse_from([
            "init-pro",
            "server",
            "--registry-addr",
            "127.0.0.1:15999",
            "--registry-tag-retention",
            "3",
            "--registry-keep-tag",
            "app:stable*",
            "--disable-registry",
        ])
        .expect("registry flags accepted");
        match cli.command {
            Some(Command::Server(s)) => {
                assert_eq!(s.registry_addr, "127.0.0.1:15999");
                assert_eq!(s.registry_tag_retention, 3);
                assert_eq!(s.registry_keep_tag, vec!["app:stable*".to_string()]);
                assert!(s.disable_registry);
            }
            _ => panic!("expected Server"),
        }
    }

    /// T8.3 (Q56): `--pipeline-dir`/`--disable-pipeline` are init-pro (not
    /// k3s) flags, so they must NOT be in the T0.4 noop-strip table -- this
    /// parse proves they survive `strip_noop` and reach clap end-to-end
    /// (a registration mistake would silently drop them from argv).
    #[test]
    fn pipeline_flags_survive_noop_strip_and_parse() {
        let cli = Cli::try_parse_from([
            "init-pro",
            "server",
            "--pipeline-dir",
            "/tmp/pl",
            "--disable-pipeline",
        ])
        .expect("pipeline flags accepted");
        match cli.command {
            Some(Command::Server(s)) => {
                assert_eq!(s.pipeline_dir, Some(std::path::PathBuf::from("/tmp/pl")));
                assert!(s.disable_pipeline);
            }
            _ => panic!("expected Server"),
        }
    }

    /// A type-correct wired flag must be accepted (no "unknown" error).
    #[test]
    fn server_accepts_wired_flags_without_error() {
        let argv = [
            "init-pro",
            "server",
            "--data-dir",
            "/tmp/dd",
            "--disable",
            "coredns",
            "--datastore-endpoint",
            "mysql://x",
            "--cluster-init",
            "--token",
            "secret",
        ];
        let cli = Cli::try_parse_from(argv).expect("wired flags accepted");
        match cli.command {
            Some(Command::Server(s)) => {
                assert_eq!(s.disable, vec!["coredns".to_string()]);
                assert!(s.cluster_init);
                assert_eq!(s.shared.token.as_deref(), Some("secret"));
            }
            _ => panic!("expected Server"),
        }
    }
}
