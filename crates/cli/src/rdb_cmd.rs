//! `init-pro rdb` — management CLI for the embedded distributed RDB cluster.
//!
//! Queries live RDB HTTP admin endpoints (`/admin/cluster/status`,
//! `/admin/k3as/topology`, `/healthz`, `/readyz`) and the Kubernetes
//! `ConfigMap/kube-system/k3as-rdb-topology` with table and JSON output.
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use kubelet::HttpJson;
use rdb_cluster::{
    fetch_cluster_status, fetch_health, fetch_topology, HealthSnapshot, OrkvClusterStatus,
    RdbTopology, DEFAULT_SERVER_HTTP_BIND, TOPOLOGY_CONFIGMAP, TOPOLOGY_NAMESPACE,
};

use crate::rdb_agent::parse_topology_from_configmap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputFmt {
    Table,
    Json,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RdbCliOpts {
    subcmd: String,
    addr: String,
    addr_explicit: bool,
    server: Option<String>,
    kubeconfig: Option<PathBuf>,
    token: Option<String>,
    output: OutputFmt,
}

pub fn usage() -> &'static str {
    "Manage and inspect the embedded distributed RDB cluster (OrkvNativeCluster + ExtentRuntime)\n\
     \n\
     Usage: init-pro rdb <COMMAND> [OPTIONS]\n\
     \n\
     Commands:\n\
       status   Show local or remote RDB node role, epoch, leader, and replication status\n\
       nodes    List all k3as nodes registered in the distributed RDB cluster topology\n\
       health   Probe node /healthz and /readyz endpoints\n\
     \n\
     Options:\n\
       --addr <URL>          RDB node HTTP admin URL (default: http://127.0.0.1:18379)\n\
       --server <URL>        k3as apiserver URL for topology queries (default: http://127.0.0.1:6443)\n\
       --kubeconfig <PATH>   Path to kubeconfig file for apiserver authentication\n\
       --token <TOKEN>       Optional bearer token for RDB admin HTTP authentication\n\
       -o, --output <FMT>    Output format: table|json (default: table)\n\
       -h, --help            Print help\n"
}

fn env_nonempty(k: &str) -> Option<String> {
    std::env::var(k).ok().filter(|s| !s.trim().is_empty())
}

fn take_val<'a>(args: &'a [String], i: &mut usize, flag: &str) -> Result<&'a str, String> {
    let v = args
        .get(*i + 1)
        .ok_or_else(|| format!("{flag} requires a value"))?;
    *i += 2;
    Ok(v.as_str())
}

fn parse_output_fmt(raw: &str) -> Result<OutputFmt, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "table" => Ok(OutputFmt::Table),
        "json" => Ok(OutputFmt::Json),
        other => Err(format!("invalid --output '{other}': expected table|json")),
    }
}

fn parse_args(args: &[String]) -> Result<RdbCliOpts, String> {
    let mut subcmd: Option<String> = None;
    let mut addr = env_nonempty("INIT_PRO_RDB_HTTP_ADDR")
        .unwrap_or_else(|| format!("http://{DEFAULT_SERVER_HTTP_BIND}"));
    let mut addr_explicit = false;
    let mut server = env_nonempty("INIT_PRO_URL");
    let mut kubeconfig = env_nonempty("KUBECONFIG").map(PathBuf::from);
    let mut token = env_nonempty("INIT_PRO_RDB_TOKEN");
    let mut output = OutputFmt::Table;

    let mut i = 0usize;
    while i < args.len() {
        let a = args[i].as_str();
        if let Some(v) = a.strip_prefix("--addr=") {
            addr = v.to_string();
            addr_explicit = true;
            i += 1;
        } else if a == "--addr" {
            addr = take_val(args, &mut i, "--addr")?.to_string();
            addr_explicit = true;
        } else if let Some(v) = a.strip_prefix("--server=") {
            server = Some(v.to_string());
            i += 1;
        } else if a == "--server" {
            server = Some(take_val(args, &mut i, "--server")?.to_string());
        } else if let Some(v) = a.strip_prefix("--kubeconfig=") {
            kubeconfig = Some(PathBuf::from(v));
            i += 1;
        } else if a == "--kubeconfig" {
            kubeconfig = Some(PathBuf::from(take_val(args, &mut i, "--kubeconfig")?));
        } else if let Some(v) = a.strip_prefix("--token=") {
            token = Some(v.to_string());
            i += 1;
        } else if a == "--token" {
            token = Some(take_val(args, &mut i, "--token")?.to_string());
        } else if let Some(v) = a
            .strip_prefix("--output=")
            .or_else(|| a.strip_prefix("-o="))
        {
            output = parse_output_fmt(v)?;
            i += 1;
        } else if a == "-o" || a == "--output" {
            output = parse_output_fmt(take_val(args, &mut i, "-o/--output")?)?;
        } else if a.starts_with('-') {
            return Err(format!("unknown flag '{a}' (see `init-pro rdb --help`)"));
        } else if subcmd.is_none() {
            subcmd = Some(a.to_string());
            i += 1;
        } else {
            return Err(format!("unexpected positional argument '{a}'"));
        }
    }
    let cmd =
        subcmd.ok_or_else(|| "missing subcommand (expected status|nodes|health)".to_string())?;
    if !matches!(cmd.as_str(), "status" | "nodes" | "health") {
        return Err(format!(
            "unknown subcommand '{cmd}' (expected status|nodes|health)"
        ));
    }
    Ok(RdbCliOpts {
        subcmd: cmd,
        addr,
        addr_explicit,
        server,
        kubeconfig,
        token,
        output,
    })
}

fn load_kubeconfig_hint(path: &Path) -> (Option<String>, Option<String>, Option<Vec<u8>>) {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return (None, None, None);
    };
    let (mut server, mut token, mut ca_pem) = (None, None, None);
    for line in raw.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("server:") {
            let v = rest.trim().trim_matches('"').trim_matches('\'');
            if !v.is_empty() && server.is_none() {
                server = Some(v.to_string());
            }
        } else if let Some(rest) = t.strip_prefix("token:") {
            let v = rest.trim().trim_matches('"').trim_matches('\'');
            if !v.is_empty() && token.is_none() {
                token = Some(v.to_string());
            }
        } else if let Some(rest) = t.strip_prefix("certificate-authority-data:") {
            let v = rest.trim().trim_matches('"').trim_matches('\'');
            if !v.is_empty() && ca_pem.is_none() {
                let compact: String = v.chars().filter(|c| !c.is_whitespace()).collect();
                ca_pem = common::b64::decode(&compact).ok();
            }
        } else if let Some(rest) = t.strip_prefix("certificate-authority:") {
            let v = rest.trim().trim_matches('"').trim_matches('\'');
            if !v.is_empty() && ca_pem.is_none() {
                ca_pem = std::fs::read(v).ok();
            }
        }
    }
    (server, token, ca_pem)
}

async fn fetch_topology_best_effort(opts: &RdbCliOpts) -> Result<RdbTopology, String> {
    if opts.addr_explicit {
        return fetch_topology(&opts.addr, opts.token.as_deref()).await;
    }
    let (kc_srv, kc_tok, kc_ca) = opts
        .kubeconfig
        .as_deref()
        .map(load_kubeconfig_hint)
        .unwrap_or((None, None, None));
    let api_url = opts
        .server
        .clone()
        .or(kc_srv)
        .unwrap_or_else(|| "http://127.0.0.1:6443".to_string());
    let api_tok = kc_tok.or_else(|| opts.token.clone());
    if let Ok(client) = HttpJson::parse_url_with_ca(&api_url, kc_ca) {
        let client = client.with_token(api_tok);
        let cm_path =
            format!("/api/v1/namespaces/{TOPOLOGY_NAMESPACE}/configmaps/{TOPOLOGY_CONFIGMAP}");
        if let Ok((200, body)) = client.get_json(&cm_path).await {
            if let Some(topo) = parse_topology_from_configmap(&body) {
                return Ok(topo);
            }
        }
    }
    fetch_topology(&opts.addr, opts.token.as_deref()).await
}

fn format_status_table(st: &OrkvClusterStatus) -> String {
    format!(
        "NODE_ID  ROLE        REPL_MODE             EPOCH     REGIONS  LEASE  APPLIED_LSN  REPL_ADDR          ADVERTISE_ADDR\n\
         {:<7}  {:<10}  {:<20}  {}:{:<7}  {:<7}  {:<5}  {:<11}  {:<17}  {}\n",
        st.node_id,
        st.role.as_str(),
        st.repl_mode.as_str(),
        st.epoch.term,
        st.epoch.conf_ver,
        st.region_count,
        if st.lease_valid { "ok" } else { "no" },
        st.applied_lsn,
        st.repl_addr,
        st.advertise_addr
    )
}

fn dash_or(s: &str) -> &str {
    if s.is_empty() {
        "-"
    } else {
        s
    }
}

fn format_nodes_table(topo: &RdbTopology) -> String {
    let mut out = format!(
        "CLUSTER_ID={} VERSION={} LEADER_ID={} NODES={}\n\
         NODE_ID  NAME              ROLE      STATE      REPL_ADDR          RESP_ADDR          HTTP_ADDR          EXTENT_ADDR        FRONTS\n",
        topo.cluster_id, topo.version, topo.leader_id, topo.nodes.len()
    );
    for n in &topo.nodes {
        let extras: Vec<String> = [
            ("mysql", &n.mysql_addr),
            ("pg", &n.pg_addr),
            ("hrana", &n.hrana_addr),
            ("s3", &n.s3_addr),
        ]
        .into_iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
        let extra_str = if extras.is_empty() {
            "-".to_string()
        } else {
            extras.join(",")
        };
        out.push_str(&format!(
            "{:<7}  {:<16}  {:<8}  {:<9}  {:<17}  {:<17}  {:<17}  {:<17}  {}\n",
            n.node_id,
            n.node_name,
            n.role,
            n.state,
            dash_or(&n.repl_addr),
            dash_or(&n.resp_addr),
            dash_or(&n.http_addr),
            dash_or(&n.extent_addr),
            extra_str
        ));
    }
    out
}

fn format_health_table(h: &HealthSnapshot) -> String {
    format!(
        "ENDPOINT  HTTP  OK\n/healthz  {:<4}  {}\n/readyz   {:<4}  {}\n",
        h.healthz_status,
        h.healthz_status == 200,
        h.readyz_status,
        h.readyz_status == 200
    )
}

async fn execute_rdb(opts: RdbCliOpts) -> Result<ExitCode, String> {
    match opts.subcmd.as_str() {
        "status" => {
            let st = fetch_cluster_status(&opts.addr, opts.token.as_deref()).await?;
            match opts.output {
                OutputFmt::Json => println!(
                    "{}",
                    serde_json::to_string_pretty(&st).map_err(|e| e.to_string())?
                ),
                OutputFmt::Table => print!("{}", format_status_table(&st)),
            }
            Ok(ExitCode::SUCCESS)
        }
        "nodes" => {
            let topo = fetch_topology_best_effort(&opts).await?;
            match opts.output {
                OutputFmt::Json => println!(
                    "{}",
                    serde_json::to_string_pretty(&topo).map_err(|e| e.to_string())?
                ),
                OutputFmt::Table => print!("{}", format_nodes_table(&topo)),
            }
            Ok(ExitCode::SUCCESS)
        }
        "health" => {
            let h = fetch_health(&opts.addr).await?;
            match opts.output {
                OutputFmt::Json => println!(
                    "{}",
                    serde_json::to_string_pretty(&h).map_err(|e| e.to_string())?
                ),
                OutputFmt::Table => print!("{}", format_health_table(&h)),
            }
            Ok(if h.healthz_status == 200 && h.readyz_status == 200 {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
        other => Err(format!("unknown subcommand '{other}'")),
    }
}

pub fn run_rdb(args: &[String]) -> ExitCode {
    if args.is_empty()
        || args
            .iter()
            .any(|a| matches!(a.as_str(), "-h" | "--help" | "help"))
    {
        print!("{}", usage());
        return ExitCode::SUCCESS;
    }
    let opts = match parse_args(args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("init-pro rdb: {e}");
            return ExitCode::FAILURE;
        }
    };
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("init-pro rdb: runtime init failed: {e}");
            return ExitCode::FAILURE;
        }
    };
    match rt.block_on(execute_rdb(opts)) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("init-pro rdb: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdb_cluster::{build_initial_topology, RdbBoundEndpoints};

    #[test]
    fn rdb_help_exits_zero_and_lists_commands() {
        assert_eq!(run_rdb(&["--help".to_string()]), ExitCode::SUCCESS);
        assert_eq!(run_rdb(&[]), ExitCode::SUCCESS);
        let u = usage();
        assert!(u.contains("status") && u.contains("nodes") && u.contains("health"));
    }

    #[test]
    fn parse_args_handles_flags_and_rejects_unknown() {
        let args: Vec<String> = vec![
            "nodes",
            "--server",
            "http://127.0.0.1:6443",
            "--addr=http://127.0.0.1:18379",
            "-o",
            "json",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let parsed = parse_args(&args).expect("parse ok");
        assert_eq!(parsed.subcmd, "nodes");
        assert!(parsed.addr_explicit);
        assert_eq!(parsed.output, OutputFmt::Json);
        assert!(parse_args(&["bogus".to_string()]).is_err());
    }

    #[test]
    fn format_nodes_table_includes_endpoints_and_fronts() {
        let ep = RdbBoundEndpoints {
            repl_addr: "127.0.0.1:17379".into(),
            resp_addr: "127.0.0.1:16379".into(),
            http_addr: "127.0.0.1:18379".into(),
            extent_addr: "127.0.0.1:17380".into(),
            s3_addr: "127.0.0.1:19000".into(),
            ..Default::default()
        };
        let topo = build_initial_topology(1, "srv-1", &ep);
        let out = format_nodes_table(&topo);
        assert!(
            out.contains("srv-1")
                && out.contains("127.0.0.1:17379")
                && out.contains("s3=127.0.0.1:19000")
        );
    }
}
