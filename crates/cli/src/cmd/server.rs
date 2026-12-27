//! `init-pro server` — k3s-compatible accept-wired flags (Table A, scope `S`).

use crate::cmd::WiredShared;

/// `init-pro server` wired flags (accept-wired subset, Q9).
///
/// Phase 1 captures these into a typed struct; honoring them lands with the
/// owning layers (etcd T2.x, datastore T2.x, component controllers T6.x).
#[derive(Debug, Clone, clap::Args)]
pub struct ServerCmd {
    #[command(flatten)]
    pub shared: WiredShared,

    #[command(flatten)]
    pub rdb: crate::cmd::RdbFlags,

    /// IP address the API server binds on (k3s `--bind-address` parity).
    /// env `INIT_PRO_BIND_ADDRESS`.
    #[arg(
        long = "bind-address",
        env = "INIT_PRO_BIND_ADDRESS",
        default_value = "127.0.0.1",
        value_name = "IP"
    )]
    pub bind_address: String,

    /// Secure port the API server listens on (k3s `--https-listen-port` parity).
    /// h2c by default (Q47: cleartext stays the default; TLS is opt-in via
    /// `--tls-san`); this is the discovery port.
    /// env `INIT_PRO_HTTPS_LISTEN_PORT`.
    #[arg(
        long = "https-listen-port",
        env = "INIT_PRO_HTTPS_LISTEN_PORT",
        default_value_t = 6443,
        value_name = "PORT"
    )]
    pub https_listen_port: u16,

    /// Disable packaged components (validated against `DisableItems` in A4).
    #[arg(long = "disable", value_delimiter = ',')]
    pub disable: Vec<String>,

    /// Disable embedded etcd (etcd runtime = T2.1).
    #[arg(long = "disable-etcd")]
    pub disable_etcd: bool,

    /// Disable the apiserver.
    #[arg(long = "disable-apiserver")]
    pub disable_apiserver: bool,

    /// Disable the local kubelet/agent run.
    #[arg(long = "disable-agent")]
    pub disable_agent: bool,

    /// Disable kube-controller-manager.
    #[arg(long = "disable-controller-manager")]
    pub disable_controller_manager: bool,

    /// Disable kube-scheduler.
    #[arg(long = "disable-scheduler")]
    pub disable_scheduler: bool,

    /// kube-scheduler arg passthrough (`KEY=VALUE`, repeatable). `config=<path>`
    /// loads a KubeSchedulerConfiguration JSON whose `extenders` wire the HTTP
    /// extender seam (T3.2, Q3/Q23); other keys are accepted as no-ops for now.
    #[arg(long = "kube-scheduler-arg", value_name = "KEY=VALUE")]
    pub kube_scheduler_arg: Vec<String>,

    /// Disable the k3s cloud-controller-manager.
    #[arg(long = "disable-cloud-controller")]
    pub disable_cloud_controller: bool,

    /// Disable kube-proxy.
    #[arg(long = "disable-kube-proxy")]
    pub disable_kube_proxy: bool,

    /// Ingress gateway listen address (T5.5 S41 slice, Q32; init-pro
    /// extension — k3s delegates Ingress to traefik): `IP:PORT` binds the
    /// openrusty L7 gateway that routes `networking.k8s.io/v1` Ingress
    /// host/path rules to Service backends (exact host match). Unset (the
    /// default) keeps the gateway off — only the per-nodePort listeners
    /// serve. Malformed input is fatal; conflicts with
    /// `--disable-kube-proxy` (the gateway rides the service plane).
    /// env `INIT_PRO_INGRESS_LISTEN`.
    #[arg(
        long = "ingress-listen",
        env = "INIT_PRO_INGRESS_LISTEN",
        value_name = "ADDR"
    )]
    pub ingress_listen: Option<String>,

    /// Optional Ingress TLS/WSS listen address (TODO 05-4, e.g. `0.0.0.0:443`).
    /// Shares the live openrusty Ingress gateway; requires `--ingress-listen`.
    /// env `INIT_PRO_INGRESS_TLS_LISTEN`.
    #[arg(
        long = "ingress-tls-listen",
        env = "INIT_PRO_INGRESS_TLS_LISTEN",
        value_name = "ADDR"
    )]
    pub ingress_tls_listen: Option<String>,

    /// SANs (IP or DNS, repeatable or comma-separated) for the auto-managed
    /// Ingress TLS certificate stored under `<data-dir>/server/router-tls/`.
    /// env `INIT_PRO_INGRESS_TLS_SAN`.
    #[arg(
        long = "ingress-tls-san",
        env = "INIT_PRO_INGRESS_TLS_SAN",
        value_name = "SAN"
    )]
    pub ingress_tls_san: Vec<String>,

    /// Embedded anyhome NFSv3 memory service listen address (T-anyhome,
    /// Q36): NFS/MOUNT/portmap multiplex on this ONE port; export `/`.
    /// env `INIT_PRO_ANYHOME_ADDR`. v1 assumes bind==advertise: pods dial
    /// this same address; the split advertise address is Phase B (Q36).
    #[arg(
        long = "anyhome-addr",
        env = "INIT_PRO_ANYHOME_ADDR",
        default_value = "127.0.0.1:11111",
        value_name = "ADDR"
    )]
    pub anyhome_addr: String,

    /// Disable the embedded anyhome workspace plane (T-anyhome, Q36).
    /// env `INIT_PRO_DISABLE_ANYHOME`: clap v4 reads the env value through
    /// the bool value parser, so ONLY the exact spellings `true`/`false`
    /// are accepted — `1`/`0` (and any other casing, e.g. `TRUE`) fail the
    /// parse; an unset env + no flag leaves anyhome enabled.
    #[arg(long = "disable-anyhome", env = "INIT_PRO_DISABLE_ANYHOME")]
    pub disable_anyhome: bool,

    /// Embedded image registry listen address (T6.3, Q40): Docker Registry
    /// HTTP API v2 (ping/catalog/tags/manifests/blobs) on this ONE port.
    /// env `INIT_PRO_REGISTRY_ADDR`. Defaults to `registry::DEFAULT_ADDR`
    /// (port 5000 collides with macOS AirPlay); v1 assumes bind==advertise.
    #[arg(
        long = "registry-addr",
        env = "INIT_PRO_REGISTRY_ADDR",
        default_value = "127.0.0.1:15000",
        value_name = "ADDR"
    )]
    pub registry_addr: String,

    /// Disable the embedded image registry (T6.3, Q40).
    /// env `INIT_PRO_DISABLE_REGISTRY`: like `--disable-anyhome`, clap v4
    /// reads the env value through the bool value parser, so ONLY the exact
    /// spellings `true`/`false` are accepted; an unset env + no flag leaves
    /// the registry enabled.
    #[arg(long = "disable-registry", env = "INIT_PRO_DISABLE_REGISTRY")]
    pub disable_registry: bool,

    /// Keep newest N tags per repository; 0 = unlimited (T6.3, Q40).
    /// env `INIT_PRO_REGISTRY_TAG_RETENTION`.
    #[arg(
        long = "registry-tag-retention",
        env = "INIT_PRO_REGISTRY_TAG_RETENTION",
        default_value_t = 10,
        value_name = "N"
    )]
    pub registry_tag_retention: usize,

    /// Keep-forever repo:tag glob pattern (`*` wildcard), repeatable;
    /// patterns never count toward retention (T6.3, Q40).
    /// env `INIT_PRO_REGISTRY_KEEP_TAG` (one pattern per env value; repeat
    /// the flag for more) — unioned with the on-disk `keep.json` list.
    #[arg(
        long = "registry-keep-tag",
        env = "INIT_PRO_REGISTRY_KEEP_TAG",
        value_name = "REPO:TAG"
    )]
    pub registry_keep_tag: Vec<String>,

    /// Disable the embedded CI/CD pipeline controller (T8.3, Q56).
    /// Existing `ServicePipeline` objects and their Build / canary children
    /// are left untouched: with the plane off there is no pipeline informer,
    /// so the garbage collector treats the `ServicePipeline` owner view as
    /// non-authoritative and never reaps those dependents (every other
    /// owner kind keeps collecting normally).
    /// env `INIT_PRO_DISABLE_PIPELINE`: clap v4 reads the env value through
    /// the bool value parser (`true`/`false` only); an unset env + no flag
    /// leaves the pipeline plane enabled.
    #[arg(long = "disable-pipeline", env = "INIT_PRO_DISABLE_PIPELINE")]
    pub disable_pipeline: bool,

    /// Scratch directory for ServicePipeline `docker save` tarballs
    /// (T8.3, Q56); defaults to `<data-dir>/pipeline`.
    /// env `INIT_PRO_PIPELINE_DIR`.
    #[arg(
        long = "pipeline-dir",
        env = "INIT_PRO_PIPELINE_DIR",
        value_name = "DIR"
    )]
    pub pipeline_dir: Option<std::path::PathBuf>,

    /// Disable the network-policy controller. ACCEPT-NOOP-WARN on
    /// `server` (T4.4, Q64): enforcement is a NODE concern — the
    /// agent-side iptables keeper is disabled by the agent's own
    /// `--disable-network-policy`; NetworkPolicy objects stay
    /// accepted/stored either way (a WARN fires at server boot).
    #[arg(long = "disable-network-policy")]
    pub disable_network_policy: bool,

    /// Disable the helm controller.
    #[arg(long = "disable-helm-controller")]
    pub disable_helm_controller: bool,

    /// External datastore DSN (storage backend wiring = T2.x).
    /// env `INIT_PRO_DATASTORE_ENDPOINT`.
    #[arg(long = "datastore-endpoint", env = "INIT_PRO_DATASTORE_ENDPOINT")]
    pub datastore_endpoint: Option<String>,

    /// Bootstrap a new cluster (etcd init = T2.1/T3.4).
    /// env `INIT_PRO_CLUSTER_INIT`.
    #[arg(long = "cluster-init", env = "INIT_PRO_CLUSTER_INIT")]
    pub cluster_init: bool,

    /// Static-token authentication CSV (T1.3a, Q47): one identity per
    /// line, `token,user,uid,"groups"` (kubeadm format; the quoted groups
    /// field is a comma-separated list). Loading it arms authn + the RBAC
    /// authz subset and registers the rbac.authorization.k8s.io group —
    /// without it the API stays anonymous h2c (golden G02/G03 posture).
    /// env `INIT_PRO_TOKEN_FILE`.
    #[arg(long = "token-file", env = "INIT_PRO_TOKEN_FILE", value_name = "FILE")]
    pub token_file: Option<std::path::PathBuf>,

    /// Serving-certificate SAN entries (T1.3a, Q47): repeatable; each is an
    /// IP or DNS name. ANY entry opts the API surface into TLS (a self-
    /// signed CA + serving cert are minted at startup; no `--tls-san` =
    /// the default h2c listener, byte-identical to before).
    /// env `INIT_PRO_TLS_SAN` (repeatable).
    #[arg(long = "tls-san", env = "INIT_PRO_TLS_SAN", value_name = "SAN")]
    pub tls_san: Vec<String>,

    /// Write kubeconfig for admin client (`kubectl`) to this path (k3s `-o` /
    /// `--write-kubeconfig` parity; defaults to `<data-dir>/server/kubeconfig.yaml`).
    /// env `INIT_PRO_WRITE_KUBECONFIG`.
    #[arg(
        short = 'o',
        long = "write-kubeconfig",
        env = "INIT_PRO_WRITE_KUBECONFIG",
        value_name = "FILE"
    )]
    pub write_kubeconfig: Option<std::path::PathBuf>,

    /// IPv4 CIDR range for pod IPs. The node-cidr controller carves each
    /// Node a `/24` out of it (`spec.podCIDR`, flanneld's lease source) —
    /// the k3s `--cluster-cidr` parity, T4.3 Scope A (Q34).
    /// env `INIT_PRO_CLUSTER_CIDR`.
    #[arg(
        long = "cluster-cidr",
        env = "INIT_PRO_CLUSTER_CIDR",
        default_value = "10.42.0.0/16",
        value_name = "CIDR"
    )]
    pub cluster_cidr: String,

    /// IPv4 CIDR range for Service clusterIPs. The apiserver allocates
    /// every non-headless Service a VIP from it and the Router VIP plane
    /// aliases each onto `lo` and serves it — the k3s `--service-cidr`
    /// parity, T4.3 Scope C (Q44). Malformed input is fatal.
    /// env `INIT_PRO_SERVICE_CIDR`.
    #[arg(
        long = "service-cidr",
        env = "INIT_PRO_SERVICE_CIDR",
        default_value = "10.43.0.0/16",
        value_name = "CIDR"
    )]
    pub service_cidr: String,
}
