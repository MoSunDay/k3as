//! Built-in (`clone3`) per-Pod network namespace + flannel `cni0` bridge IPAM.
//!
//! When `--container-engine builtin` runs with an explicit flannel backend
//! (`host-gw` / `vxlan`), non-host-direct Pods get a fresh `CLONE_NEWNET`
//! pause sandbox wired to `cni0` via a veth pair and a durable IP from
//! `FLANNEL_SUBNET` (`subnet.env`), with `lo` UP so multi-container Pods
//! share isolated `127.0.0.1` loopback as well as a routable Pod IP.
//! Q52 (no explicit flannel) and Q60 (`init-pro.io/rootfs: /`) keep host netns.

use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

/// Pod annotation opting one Pod into host networking (`"true"`).
pub const HOST_NETWORK_ANNOTATION: &str = "init-pro.io/host-network";

const BRIDGE_NAME: &str = "cni0";
const DEFAULT_MTU: u16 = 1500;
const LEDGER_VERSION: u32 = 1;

/// Parsed fields from `<data_dir>/agent/flannel/subnet.env`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlannelSubnet {
    pub gw_ip: Ipv4Addr,
    pub prefix_len: u8,
    pub mtu: u16,
}

/// One sandbox's leased Pod IP + host-side veth interface name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpLease {
    pub ip: String,
    pub veth: String,
}

/// Durable on-disk IPAM state (`<data_dir>/engine/ipam-ledger.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpamState {
    pub version: u32,
    pub leases: BTreeMap<String, IpLease>,
}

impl Default for IpamState {
    fn default() -> Self {
        Self {
            version: LEDGER_VERSION,
            leases: BTreeMap::new(),
        }
    }
}

/// Decide whether a sandbox uses isolated `CLONE_NEWNET` + flannel (`true`)
/// or host netns (`false`, Q52/Q60).
pub fn use_pod_netns(
    flannel_enabled: bool,
    host_direct: bool,
    annotations: &BTreeMap<String, String>,
) -> bool {
    if !flannel_enabled || host_direct {
        return false;
    }
    !annotations
        .get(HOST_NETWORK_ANNOTATION)
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
}

/// Parse flannel `subnet.env` (`FLANNEL_SUBNET=10.244.0.1/24`, `FLANNEL_MTU=1500`).
pub fn parse_subnet_env(body: &str) -> Result<FlannelSubnet, String> {
    let mut subnet_raw: Option<&str> = None;
    let mut mtu: u16 = DEFAULT_MTU;
    for line in body.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let val = v.trim().trim_matches('"');
        match k.trim() {
            "FLANNEL_SUBNET" => subnet_raw = Some(val),
            "FLANNEL_MTU" => {
                if let Some(parsed) = val.parse::<u16>().ok().filter(|&n| n >= 576) {
                    mtu = parsed;
                }
            }
            _ => {}
        }
    }
    let raw = subnet_raw.ok_or_else(|| "subnet.env missing FLANNEL_SUBNET".to_string())?;
    let (ip_str, prefix_str) = raw
        .split_once('/')
        .ok_or_else(|| format!("invalid FLANNEL_SUBNET {raw:?}: expected IP/prefix"))?;
    let gw_ip: Ipv4Addr = ip_str
        .parse()
        .map_err(|e| format!("invalid FLANNEL_SUBNET ip {ip_str:?}: {e}"))?;
    let prefix_len: u8 = prefix_str
        .parse()
        .map_err(|e| format!("invalid FLANNEL_SUBNET prefix {prefix_str:?}: {e}"))?;
    if !(8..=30).contains(&prefix_len) {
        return Err(format!("unsupported FLANNEL_SUBNET prefix /{prefix_len}"));
    }
    Ok(FlannelSubnet {
        gw_ip,
        prefix_len,
        mtu,
    })
}

/// Inclusive `(first_host, last_host)` usable IPv4 range (excluding net & bcast).
pub fn subnet_host_range(gw_ip: Ipv4Addr, prefix_len: u8) -> Result<(u32, u32), String> {
    if !(8..=30).contains(&prefix_len) {
        return Err(format!("invalid prefix length /{prefix_len}"));
    }
    let mask = !0u32 << (32 - prefix_len);
    let net = u32::from(gw_ip) & mask;
    let bcast = net | !mask;
    if bcast <= net + 2 {
        return Err(format!("subnet /{prefix_len} has no usable host addresses"));
    }
    Ok((net + 1, bcast - 1))
}

/// Choose the lowest unleased usable IPv4 in `subnet`, skipping `gw_ip`.
pub fn next_free_ip(
    subnet: &FlannelSubnet,
    leases: &BTreeMap<String, IpLease>,
) -> Option<Ipv4Addr> {
    let (first, last) = subnet_host_range(subnet.gw_ip, subnet.prefix_len).ok()?;
    let mut used = BTreeSet::from([u32::from(subnet.gw_ip)]);
    for lease in leases.values() {
        if let Ok(addr) = lease.ip.parse::<Ipv4Addr>() {
            used.insert(u32::from(addr));
        }
    }
    (first..=last)
        .find(|c| !used.contains(c))
        .map(Ipv4Addr::from)
}

/// Deterministic Linux-safe host veth name (`<= 12` chars, `< IFNAMSIZ`).
pub fn veth_name_for(sandbox_id: &str) -> String {
    let alnum: String = sandbox_id
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect();
    let tail = if alnum.len() > 8 {
        &alnum[alnum.len() - 8..]
    } else {
        &alnum
    };
    if tail.is_empty() {
        "veth00000000".to_string()
    } else {
        format!("veth{tail}")
    }
}

/// Pure allocation over `IpamState`: idempotent for an existing `sandbox_id`.
pub fn allocate_in_state(
    state: &mut IpamState,
    subnet: &FlannelSubnet,
    sandbox_id: &str,
) -> Result<IpLease, String> {
    if let Some(existing) = state.leases.get(sandbox_id) {
        return Ok(existing.clone());
    }
    let ip = next_free_ip(subnet, &state.leases).ok_or_else(|| {
        format!(
            "flannel subnet {}/{} exhausted",
            subnet.gw_ip, subnet.prefix_len
        )
    })?;
    let lease = IpLease {
        ip: ip.to_string(),
        veth: veth_name_for(sandbox_id),
    };
    state.leases.insert(sandbox_id.to_string(), lease.clone());
    Ok(lease)
}

/// Pure release step over `IpamState`.
pub fn release_in_state(state: &mut IpamState, sandbox_id: &str) -> Option<IpLease> {
    state.leases.remove(sandbox_id)
}

struct IpamLedger {
    path: PathBuf,
    state: IpamState,
}

impl IpamLedger {
    fn open(path: PathBuf) -> Self {
        let state = std::fs::read_to_string(&path)
            .ok()
            .and_then(|body| serde_json::from_str::<IpamState>(&body).ok())
            .unwrap_or_default();
        Self { path, state }
    }

    fn save(&self) -> Result<(), String> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
        }
        let tmp = self.path.with_extension("json.tmp");
        let bytes = serde_json::to_vec_pretty(&self.state)
            .map_err(|e| format!("encode ipam ledger: {e}"))?;
        std::fs::write(&tmp, bytes).map_err(|e| format!("write {}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, &self.path)
            .map_err(|e| format!("rename {}: {e}", self.path.display()))
    }
}

/// Per-agent flannel Pod-netns controller held by `EngineBackend`.
pub(crate) struct FlannelPodNet {
    subnet_env: PathBuf,
    ledger: Arc<Mutex<IpamLedger>>,
}

impl FlannelPodNet {
    pub fn open(engine_dir: &Path, subnet_env: PathBuf) -> Self {
        let ledger = IpamLedger::open(engine_dir.join("ipam-ledger.json"));
        Self {
            subnet_env,
            ledger: Arc::new(Mutex::new(ledger)),
        }
    }

    pub async fn attach(&self, sandbox_id: &str, pause_pid: u32) -> Result<IpLease, String> {
        let (subnet_env, ledger, sid) = (
            self.subnet_env.clone(),
            self.ledger.clone(),
            sandbox_id.to_string(),
        );
        tokio::task::spawn_blocking(move || attach_blocking(&subnet_env, &ledger, &sid, pause_pid))
            .await
            .map_err(|e| format!("pod net attach join: {e}"))?
    }

    pub async fn detach(&self, sandbox_id: &str, veth_hint: Option<String>) {
        let (ledger, sid) = (self.ledger.clone(), sandbox_id.to_string());
        let _ = tokio::task::spawn_blocking(move || {
            let released = {
                let mut g = ledger.lock().unwrap_or_else(|e| e.into_inner());
                let out = release_in_state(&mut g.state, &sid);
                let _ = g.save();
                out
            };
            if let Some(veth) = veth_hint.or_else(|| released.map(|r| r.veth)) {
                let _ = run_cmd("ip", &["link", "del", &veth]);
            }
        })
        .await;
    }

    pub async fn cleanup_stale(&self) {
        let ledger = self.ledger.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let stale: Vec<String> = {
                let mut g = ledger.lock().unwrap_or_else(|e| e.into_inner());
                let v = g.state.leases.values().map(|l| l.veth.clone()).collect();
                g.state.leases.clear();
                let _ = g.save();
                v
            };
            for veth in stale {
                let _ = run_cmd("ip", &["link", "del", &veth]);
            }
        })
        .await;
    }
}

fn attach_blocking(
    subnet_env: &Path,
    ledger: &Arc<Mutex<IpamLedger>>,
    sandbox_id: &str,
    pause_pid: u32,
) -> Result<IpLease, String> {
    let raw = std::fs::read_to_string(subnet_env).map_err(|e| {
        format!(
            "flannel subnet.env not ready at {}: {e}",
            subnet_env.display()
        )
    })?;
    let subnet = parse_subnet_env(&raw)?;
    ensure_bridge(&subnet)?;

    let lease = {
        let mut g = ledger.lock().unwrap_or_else(|e| e.into_inner());
        let l = allocate_in_state(&mut g.state, &subnet, sandbox_id)?;
        g.save()?;
        l
    };

    if let Err(err) = wire_veth(&lease, &subnet, pause_pid) {
        let _ = run_cmd("ip", &["link", "del", &lease.veth]);
        let mut g = ledger.lock().unwrap_or_else(|e| e.into_inner());
        release_in_state(&mut g.state, sandbox_id);
        let _ = g.save();
        return Err(err);
    }
    Ok(lease)
}

fn ensure_bridge(subnet: &FlannelSubnet) -> Result<(), String> {
    if run_cmd("ip", &["link", "show", "dev", BRIDGE_NAME]).is_err() {
        run_cmd(
            "ip",
            &["link", "add", "name", BRIDGE_NAME, "type", "bridge"],
        )?;
    }
    let mtu = subnet.mtu.to_string();
    let cidr = format!("{}/{}", subnet.gw_ip, subnet.prefix_len);
    run_cmd("ip", &["link", "set", BRIDGE_NAME, "mtu", &mtu, "up"])?;
    run_cmd("ip", &["addr", "replace", &cidr, "dev", BRIDGE_NAME])?;
    let _ = std::fs::write("/proc/sys/net/ipv4/ip_forward", b"1");
    Ok(())
}

fn wire_veth(lease: &IpLease, subnet: &FlannelSubnet, pause_pid: u32) -> Result<(), String> {
    let _ = run_cmd("ip", &["link", "del", &lease.veth]);
    let pid_s = pause_pid.to_string();
    let mtu_s = subnet.mtu.to_string();
    let ns = format!("--net=/proc/{pause_pid}/ns/net");
    let pod_cidr = format!("{}/{}", lease.ip, subnet.prefix_len);
    let gw_s = subnet.gw_ip.to_string();

    run_cmd(
        "ip",
        &[
            "link",
            "add",
            &lease.veth,
            "type",
            "veth",
            "peer",
            "name",
            "eth0",
            "netns",
            &pid_s,
        ],
    )?;
    run_cmd(
        "ip",
        &[
            "link",
            "set",
            &lease.veth,
            "mtu",
            &mtu_s,
            "master",
            BRIDGE_NAME,
            "up",
        ],
    )?;
    run_cmd("nsenter", &[&ns, "ip", "link", "set", "lo", "up"])?;
    run_cmd(
        "nsenter",
        &[&ns, "ip", "link", "set", "eth0", "mtu", &mtu_s, "up"],
    )?;
    run_cmd(
        "nsenter",
        &[&ns, "ip", "addr", "add", &pod_cidr, "dev", "eth0"],
    )?;
    run_cmd(
        "nsenter",
        &[
            &ns, "ip", "route", "replace", "default", "via", &gw_s, "dev", "eth0",
        ],
    )?;
    Ok(())
}

fn run_cmd(bin: &str, args: &[&str]) -> Result<(), String> {
    let out = Command::new(bin)
        .args(args)
        .output()
        .map_err(|e| format!("exec {bin} {}: {e}", args.join(" ")))?;
    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    Err(format!(
        "{bin} {} exited {}: {}",
        args.join(" "),
        out.status,
        stderr.trim()
    ))
}

#[cfg(test)]
#[path = "net_tests.rs"]
mod tests;
