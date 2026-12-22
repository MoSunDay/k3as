//! NetworkPolicy enforcement compiler (TODO **T4.4**, decision **Q64**):
//! pure JSON -> iptables rule program.
//!
//! Input: the cluster-wide `pods` / `namespaces` lists plus the
//! `networkpolicies` list (apiserver cluster-path collections, Q10
//! JSON-only) and this node's name. Output: the [`NetpolProgram`] — a
//! deterministic `chain -> rule lines` map that
//! [`crate::netpol_iptables`] renders into one `iptables-restore`
//! payload (dispatch chain `INIT-PRO-NPOL-FWD` + per-pod
//! `INIT-PRO-NPOL-{I,E}<12hex>` chains, 27 chars <= iptables' 28).
//!
//! Semantics (upstream networking.k8s.io/v1, supported subset Q59/Q64):
//! - a pod is ISOLATED for a direction when >= 1 policy selecting it
//!   polices that direction (`policyTypes` after upstream defaulting);
//!   the allow set is the union over ALL selecting policies of
//!   (peer x port);
//! - a rule with NO peers allows all addresses for its ports (upstream);
//! - peers expand to concrete IPv4 CIDRs: podSelector/namespaceSelector
//!   -> podIPs of matching pods cluster-wide, ipBlock -> `cidr` minus
//!   `except` ([`crate::netpol_cidr`]);
//! - numeric `port` plus optional `endPort` range (`--dport <port>:<endPort>`)
//!   are compiled fail-closed (invalid/out-of-range `endPort` or unknown
//!   `protocol` is skipped, never fail-open);
//! - deny is `-j REJECT` (fail-fast: probes see refusal, not a silent
//!   drop), preceded by a conntrack `RELATED,ESTABLISHED` ACCEPT so
//!   replies to allowed flows survive (upstream posture).
//!
//! Exclusions (Q52): `hostNetwork` pods and pods without a podIP are
//! never policed (no stable address); builtin-engine nodes never spawn
//! the keeper at all — those pods share the host netns (see the spawn
//! gate in `runtime::run_supervised`).
//!
//! Pure module: no I/O, no clocks — output is a function of the JSON
//! inputs (testable without iptables).

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use api::{effective_policy_types, label_selector_matches};
use serde_json::Value;

use crate::netpol_cidr::subtract_cidr;

/// iptables chain prefix for every T4.4 chain (also the teardown/prune
/// marker in [`crate::netpol_iptables`]).
pub(crate) const CHAIN_PREFIX: &str = "INIT-PRO-NPOL-";
/// Dispatch chain jumped from `FORWARD` (inserted via `iptables -I`,
/// NOT via restore — see [`crate::netpol_iptables::ensure_dispatch_jump`]).
pub(crate) const DISPATCH_CHAIN: &str = "INIT-PRO-NPOL-FWD";

const CONNTRACK_ACCEPT: &str = "-m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT";
const REJECT_RULE: &str = "-j REJECT";

/// The compiled rule program: chain name -> the `-A <chain> ...` rule
/// bodies (the dispatch chain included). `BTreeMap` keeps the rendered
/// payload deterministic (idempotent re-applies, stable tests).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct NetpolProgram {
    pub chains: BTreeMap<String, Vec<String>>,
}

/// Borrowed pod facts (zero JSON value cloning; `/32` CIDR formatted once).
struct PodFacts<'a> {
    ns: &'a str,
    uid: &'a str,
    cidr: String,
    labels: Option<&'a Value>,
}

/// Per-namespace pod buckets + label inverted index built once per compile.
struct PodIndex<'a> {
    pods: Vec<PodFacts<'a>>,
    by_ns: HashMap<&'a str, Vec<usize>>,
    by_ns_label_kv: HashMap<&'a str, HashMap<&'a str, HashMap<&'a str, Vec<usize>>>>,
    local_pods: Vec<usize>,
    local_namespaces: HashSet<&'a str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PortSpec {
    proto: &'static str,
    port: u16,
    end_port: Option<u16>,
}

/// `None` = all ports AND protocols (a rule without `ports`, upstream).
type PortEntry = Option<PortSpec>;

/// Pre-indexed policy scoped to one namespace; direction rule sets compile
/// lazily at most once even when hundreds of local pods match the policy.
struct CompiledPolicy<'a> {
    ns: &'a str,
    spec: &'a Value,
    pod_selector: &'a Value,
    has_ingress: bool,
    has_egress: bool,
    ingress_lines: Option<Vec<String>>,
    egress_lines: Option<Vec<String>>,
}

/// 12-hex chain suffix from a pod UID (UUIDs strip to 32 hex chars; the
/// first 12 identify the per-pod chains — 27-char names stay under the
/// 28-char iptables limit).
pub(crate) fn chain_suffix(uid: &str) -> String {
    let mut hex: String = uid
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .take(12)
        .flat_map(char::to_lowercase)
        .collect();
    while hex.len() < 12 {
        hex.push('0');
    }
    hex
}

fn default_namespace(meta: Option<&Value>) -> &str {
    meta.and_then(|m| m.get("namespace"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("default")
}

/// Parse a `PodList` into policed pod candidates and build namespace + label
/// inverted indexes in a single pass.
fn build_pod_index<'a>(pods_list: &'a Value, node: &str) -> PodIndex<'a> {
    let items = pods_list
        .get("items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut pods = Vec::with_capacity(items.len());
    let mut by_ns: HashMap<&'a str, Vec<usize>> = HashMap::new();
    let mut by_ns_label_kv: HashMap<&'a str, HashMap<&'a str, HashMap<&'a str, Vec<usize>>>> =
        HashMap::new();
    let mut local_pods = Vec::new();
    let mut local_namespaces = HashSet::new();

    for pod in items {
        let spec = pod.get("spec");
        if spec
            .and_then(|s| s.get("hostNetwork"))
            .and_then(Value::as_bool)
            == Some(true)
        {
            continue;
        }
        let Some(ip) = pod
            .get("status")
            .and_then(|s| s.get("podIP"))
            .and_then(Value::as_str)
            .filter(|ip| ip.parse::<std::net::Ipv4Addr>().is_ok())
        else {
            continue;
        };
        let meta = pod.get("metadata");
        let ns = default_namespace(meta);
        let uid = meta
            .and_then(|m| m.get("uid"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let pod_node = spec
            .and_then(|s| s.get("nodeName"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let labels = meta.and_then(|m| m.get("labels"));

        let idx = pods.len();
        if pod_node == node {
            local_pods.push(idx);
            local_namespaces.insert(ns);
        }
        by_ns.entry(ns).or_default().push(idx);
        if let Some(map) = labels.and_then(Value::as_object) {
            let ns_idx = by_ns_label_kv.entry(ns).or_default();
            for (k, v) in map {
                if let Some(s) = v.as_str() {
                    ns_idx
                        .entry(k.as_str())
                        .or_default()
                        .entry(s)
                        .or_default()
                        .push(idx);
                }
            }
        }
        let mut cidr = String::with_capacity(ip.len() + 3);
        cidr.push_str(ip);
        cidr.push_str("/32");
        pods.push(PodFacts {
            ns,
            uid,
            cidr,
            labels,
        });
    }

    PodIndex {
        pods,
        by_ns,
        by_ns_label_kv,
        local_pods,
        local_namespaces,
    }
}

/// Borrow `namespace -> labels` from a `NamespaceList` (zero clones).
fn collect_ns_labels(ns_list: &Value) -> HashMap<&str, Option<&Value>> {
    let mut map = HashMap::new();
    let Some(items) = ns_list.get("items").and_then(Value::as_array) else {
        return map;
    };
    for ns in items {
        let Some(meta) = ns.get("metadata") else {
            continue;
        };
        if let Some(name) = meta.get("name").and_then(Value::as_str) {
            map.insert(name, meta.get("labels"));
        }
    }
    map
}

fn port_entries(ports: Option<&[Value]>) -> Vec<PortEntry> {
    let Some(entries) = ports.filter(|p| !p.is_empty()) else {
        return vec![None];
    };
    entries
        .iter()
        .filter_map(|p| -> Option<PortEntry> {
            let proto = match p.get("protocol").and_then(Value::as_str) {
                None | Some("TCP") => "tcp",
                Some("UDP") => "udp",
                Some(other) => {
                    tracing::warn!(
                        target: "init-pro",
                        protocol = ?other,
                        "netpol: unknown port protocol skipped (fail-closed)"
                    );
                    return None;
                }
            };
            let port = p
                .get("port")
                .and_then(Value::as_i64)
                .filter(|n| (1..=65535).contains(n))? as u16;
            let end_port = match p.get("endPort") {
                None | Some(Value::Null) => None,
                Some(v) => {
                    let Some(end) = v.as_i64().filter(|n| *n >= i64::from(port) && *n <= 65535)
                    else {
                        tracing::warn!(
                            target: "init-pro",
                            port,
                            end_port = ?v,
                            "netpol: invalid endPort skipped (fail-closed)"
                        );
                        return None;
                    };
                    let end = end as u16;
                    (end > port).then_some(end)
                }
            };
            Some(Some(PortSpec {
                proto,
                port,
                end_port,
            }))
        })
        .collect()
}

/// Visit every pod index in `ns` matching `pod_sel`, using the per-namespace
/// label inverted index whenever `matchLabels` contains string constraints.
fn collect_matching_cidrs_in_ns(
    pod_index: &PodIndex<'_>,
    ns: &str,
    pod_sel: &Value,
    out: &mut BTreeSet<String>,
) {
    let Some(ns_pods) = pod_index.by_ns.get(ns) else {
        return;
    };
    let sel_obj = pod_sel.as_object();
    let match_labels = sel_obj
        .and_then(|s| s.get("matchLabels"))
        .and_then(Value::as_object)
        .filter(|m| !m.is_empty());
    let has_exprs = sel_obj
        .and_then(|s| s.get("matchExpressions"))
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());

    // Fast path 1: empty selector matches every pod in `ns`.
    if match_labels.is_none() && !has_exprs {
        for &idx in ns_pods {
            out.insert(pod_index.pods[idx].cidr.clone());
        }
        return;
    }

    // Fast path 2: string matchLabels -> pick shortest inverted posting list.
    if let Some(ml) = match_labels {
        if ml.values().all(|v| v.is_string()) {
            let Some(ns_kv) = pod_index.by_ns_label_kv.get(ns) else {
                return;
            };
            let mut shortest: Option<&[usize]> = None;
            for (k, v) in ml {
                let want = v.as_str().unwrap_or("");
                let Some(ids) = ns_kv.get(k.as_str()).and_then(|m| m.get(want)) else {
                    return;
                };
                if shortest.is_none_or(|cur| ids.len() < cur.len()) {
                    shortest = Some(ids.as_slice());
                }
            }
            if let Some(candidates) = shortest {
                let exact_single = ml.len() == 1 && !has_exprs;
                for &idx in candidates {
                    let pod = &pod_index.pods[idx];
                    if exact_single || label_selector_matches(pod.labels, pod_sel) {
                        out.insert(pod.cidr.clone());
                    }
                }
                return;
            }
        }
    }

    // Fallback: matchExpressions-only or non-string matchLabels value.
    for &idx in ns_pods {
        let pod = &pod_index.pods[idx];
        if label_selector_matches(pod.labels, pod_sel) {
            out.insert(pod.cidr.clone());
        }
    }
}

/// Expand one peer into `out` IPv4 CIDRs using namespace bucketing and the
/// label inverted index.
fn expand_peer_cidrs(
    peer: &Value,
    policy_ns: &str,
    pod_index: &PodIndex<'_>,
    ns_labels: &HashMap<&str, Option<&Value>>,
    out: &mut BTreeSet<String>,
) {
    if let Some(block) = peer.get("ipBlock") {
        let Some(cidr) = block.get("cidr").and_then(Value::as_str) else {
            return;
        };
        let except: Vec<String> = block
            .get("except")
            .and_then(Value::as_array)
            .map(|xs| {
                xs.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        out.extend(subtract_cidr(cidr, &except));
        return;
    }

    let ns_sel = peer.get("namespaceSelector");
    let pod_sel = peer.get("podSelector").unwrap_or(&Value::Null);
    match ns_sel {
        None => collect_matching_cidrs_in_ns(pod_index, policy_ns, pod_sel, out),
        Some(sel) => {
            for &ns in pod_index.by_ns.keys() {
                let labels = ns_labels.get(ns).copied().flatten();
                if label_selector_matches(labels, sel) {
                    collect_matching_cidrs_in_ns(pod_index, ns, pod_sel, out);
                }
            }
        }
    }
}

fn rule_peer_cidrs(
    peers: Option<&[Value]>,
    policy_ns: &str,
    pod_index: &PodIndex<'_>,
    ns_labels: &HashMap<&str, Option<&Value>>,
) -> BTreeSet<String> {
    let mut set = BTreeSet::new();
    let Some(peers) = peers.filter(|p| !p.is_empty()) else {
        set.insert("0.0.0.0/0".to_string());
        return set;
    };
    for peer in peers {
        expand_peer_cidrs(peer, policy_ns, pod_index, ns_labels, &mut set);
    }
    set
}

fn push_allow_lines(peer: &str, ports: &[PortEntry], peer_field: &str, out: &mut BTreeSet<String>) {
    use std::fmt::Write;
    let has_peer = peer != "0.0.0.0/0";
    for entry in ports {
        let mut line = String::with_capacity(64);
        if has_peer {
            line.push('-');
            line.push_str(peer_field);
            line.push(' ');
            line.push_str(peer);
            line.push(' ');
        }
        match entry {
            Some(PortSpec {
                proto,
                port,
                end_port: Some(end),
            }) => {
                let _ = write!(line, "-p {proto} --dport {port}:{end} -j ACCEPT");
            }
            Some(PortSpec {
                proto,
                port,
                end_port: None,
            }) => {
                let _ = write!(line, "-p {proto} --dport {port} -j ACCEPT");
            }
            None => line.push_str("-j ACCEPT"),
        }
        out.insert(line);
    }
}

/// Compile one policy's ingress or egress rules into a sorted, deduplicated
/// vector of iptables allow lines (invoked at most once per policy).
fn compile_direction_lines(
    policy_ns: &str,
    spec: &Value,
    rules_key: &str,
    peers_key: &str,
    peer_field: &str,
    pod_index: &PodIndex<'_>,
    ns_labels: &HashMap<&str, Option<&Value>>,
) -> Vec<String> {
    let Some(rules) = spec.get(rules_key).and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut lines = BTreeSet::new();
    for rule in rules {
        let peers = rule
            .get(peers_key)
            .and_then(Value::as_array)
            .map(Vec::as_slice);
        let ports = port_entries(
            rule.get("ports")
                .and_then(Value::as_array)
                .map(Vec::as_slice),
        );
        if ports.is_empty() {
            continue;
        }
        let cidrs = rule_peer_cidrs(peers, policy_ns, pod_index, ns_labels);
        for peer in &cidrs {
            push_allow_lines(peer, &ports, peer_field, &mut lines);
        }
    }
    lines.into_iter().collect()
}

/// Merge 1+ already-sorted deduplicated rule slices into one chain body with
/// conntrack ACCEPT prefix and terminal REJECT suffix.
fn build_chain_body(slices: &[&[String]]) -> Vec<String> {
    match slices {
        [] => vec![CONNTRACK_ACCEPT.to_string(), REJECT_RULE.to_string()],
        [only] => {
            let mut body = Vec::with_capacity(only.len() + 2);
            body.push(CONNTRACK_ACCEPT.to_string());
            body.extend(only.iter().cloned());
            body.push(REJECT_RULE.to_string());
            body
        }
        [a, b] => {
            let mut body = Vec::with_capacity(a.len() + b.len() + 2);
            body.push(CONNTRACK_ACCEPT.to_string());
            let (mut i, mut j) = (0usize, 0usize);
            while i < a.len() && j < b.len() {
                match a[i].cmp(&b[j]) {
                    Ordering::Less => {
                        body.push(a[i].clone());
                        i += 1;
                    }
                    Ordering::Greater => {
                        body.push(b[j].clone());
                        j += 1;
                    }
                    Ordering::Equal => {
                        body.push(a[i].clone());
                        i += 1;
                        j += 1;
                    }
                }
            }
            body.extend(a[i..].iter().cloned());
            body.extend(b[j..].iter().cloned());
            body.push(REJECT_RULE.to_string());
            body
        }
        many => {
            let mut merged: BTreeSet<&str> = BTreeSet::new();
            for s in many {
                for line in *s {
                    merged.insert(line.as_str());
                }
            }
            let mut body = Vec::with_capacity(merged.len() + 2);
            body.push(CONNTRACK_ACCEPT.to_string());
            body.extend(merged.into_iter().map(str::to_string));
            body.push(REJECT_RULE.to_string());
            body
        }
    }
}

/// Compile the full node program (see the module docs for semantics).
pub(crate) fn compile_netpol(
    pods_list: &Value,
    policies_list: &Value,
    namespaces_list: &Value,
    node: &str,
) -> NetpolProgram {
    let pod_index = build_pod_index(pods_list, node);
    let mut chains: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut dispatch: Vec<String> = Vec::new();

    if pod_index.local_pods.is_empty() {
        dispatch.push("-j RETURN".to_string());
        chains.insert(DISPATCH_CHAIN.to_string(), dispatch);
        return NetpolProgram { chains };
    }

    let ns_labels = collect_ns_labels(namespaces_list);
    let mut policies_by_ns: HashMap<&str, Vec<CompiledPolicy<'_>>> = HashMap::new();
    if let Some(items) = policies_list.get("items").and_then(Value::as_array) {
        for p in items {
            let ns = default_namespace(p.get("metadata"));
            if !pod_index.local_namespaces.contains(ns) {
                continue;
            }
            let spec = p.get("spec").unwrap_or(&Value::Null);
            let pod_selector = spec.get("podSelector").unwrap_or(&Value::Null);
            let (has_ingress, has_egress) = effective_policy_types(spec);
            policies_by_ns.entry(ns).or_default().push(CompiledPolicy {
                ns,
                spec,
                pod_selector,
                has_ingress,
                has_egress,
                ingress_lines: None,
                egress_lines: None,
            });
        }
    }

    for &pod_idx in &pod_index.local_pods {
        let pod = &pod_index.pods[pod_idx];
        let Some(ns_policies) = policies_by_ns.get_mut(pod.ns) else {
            continue;
        };
        let mut ing_idxs: Vec<usize> = Vec::new();
        let mut egr_idxs: Vec<usize> = Vec::new();
        for (pi, pol) in ns_policies.iter().enumerate() {
            if label_selector_matches(pod.labels, pol.pod_selector) {
                if pol.has_ingress {
                    ing_idxs.push(pi);
                }
                if pol.has_egress {
                    egr_idxs.push(pi);
                }
            }
        }

        if !ing_idxs.is_empty() {
            for &pi in &ing_idxs {
                let pol = &mut ns_policies[pi];
                if pol.ingress_lines.is_none() {
                    pol.ingress_lines = Some(compile_direction_lines(
                        pol.ns, pol.spec, "ingress", "from", "s", &pod_index, &ns_labels,
                    ));
                }
            }
            let slices: Vec<&[String]> = ing_idxs
                .iter()
                .map(|&pi| ns_policies[pi].ingress_lines.as_deref().unwrap_or(&[]))
                .collect();
            let chain = format!("{CHAIN_PREFIX}I{}", chain_suffix(pod.uid));
            chains.insert(chain.clone(), build_chain_body(&slices));
            dispatch.push(format!("-d {} -j {chain}", pod.cidr));
        }

        if !egr_idxs.is_empty() {
            for &pi in &egr_idxs {
                let pol = &mut ns_policies[pi];
                if pol.egress_lines.is_none() {
                    pol.egress_lines = Some(compile_direction_lines(
                        pol.ns, pol.spec, "egress", "to", "d", &pod_index, &ns_labels,
                    ));
                }
            }
            let slices: Vec<&[String]> = egr_idxs
                .iter()
                .map(|&pi| ns_policies[pi].egress_lines.as_deref().unwrap_or(&[]))
                .collect();
            let chain = format!("{CHAIN_PREFIX}E{}", chain_suffix(pod.uid));
            chains.insert(chain.clone(), build_chain_body(&slices));
            dispatch.push(format!("-s {} -j {chain}", pod.cidr));
        }
    }

    dispatch.push("-j RETURN".to_string());
    chains.insert(DISPATCH_CHAIN.to_string(), dispatch);
    NetpolProgram { chains }
}
