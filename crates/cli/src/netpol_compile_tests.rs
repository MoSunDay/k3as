//! Pure compile cases for [`crate::netpol_compile`] (TODO **T4.4**,
//! decision **Q64**) — split out of the module for the file-size cap.
//! Fixtures mirror the apiserver list bodies the keeper fetches.

use serde_json::{json, Value};

use crate::netpol_compile::{compile_netpol, NetpolProgram, DISPATCH_CHAIN};

const WEB_UID: &str = "11111111-2222-3333-4444-555555555555";
const API_UID: &str = "aaaaaaaabbbbccccddddeeeeeeeeeeee";
// chain suffixes (first 12 hex of the UID)
const WEB_CHAIN_I: &str = "INIT-PRO-NPOL-I111111112222";

fn pod(name: &str, uid: &str, ip: &str, node: &str, labels: Value) -> Value {
    json!({
        "metadata": {"name": name, "namespace": "default", "uid": uid, "labels": labels},
        "spec": {"nodeName": node},
        "status": {"podIP": ip},
    })
}

fn pods(items: Vec<Value>) -> Value {
    json!({"items": items})
}

fn nss(items: Value) -> Value {
    items
}

/// The keeper passes the raw apiserver list body; these fixtures already
/// hand the ITEMS array in, so wrap it (`{"items": [...]}`).
fn policies(items: Value) -> Value {
    json!({ "items": items })
}

fn rules_of(prog: &NetpolProgram, chain: &str) -> Vec<String> {
    prog.chains.get(chain).cloned().unwrap_or_default()
}

/// NP1 shape: an empty-podSelector Ingress policy isolates every pod in
/// the namespace; no rules => conntrack + terminal REJECT (default deny).
#[test]
fn default_deny_ingress() {
    let web = pod("web", WEB_UID, "10.42.0.5", "n1", json!({"app": "web"}));
    let prog = compile_netpol(
        &pods(vec![web]),
        &policies(
            json!([{"metadata": {"name": "deny-all", "namespace": "default"},
            "spec": {"podSelector": {}, "policyTypes": ["Ingress"]}}]),
        ),
        &nss(json!({"items": [{"metadata": {"name": "default"}}]})),
        "n1",
    );
    assert_eq!(
        rules_of(&prog, WEB_CHAIN_I),
        vec![
            "-m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT".to_string(),
            "-j REJECT".to_string(),
        ]
    );
    // dispatch: destination match on the pod IP, then the terminal RETURN
    assert_eq!(
        rules_of(&prog, DISPATCH_CHAIN),
        vec![
            format!("-d 10.42.0.5/32 -j {WEB_CHAIN_I}"),
            "-j RETURN".to_string(),
        ]
    );
    // not egress-isolated: no E chain for this pod
    assert!(!prog.chains.contains_key("INIT-PRO-NPOL-E111111112222"));
}

/// NP2 shape: selected pods allow labeled peers on a port; non-selected
/// pods stay untouched (default allow, upstream).
#[test]
fn selected_allow_with_port() {
    let web = pod("web", WEB_UID, "10.42.0.5", "n1", json!({"app": "web"}));
    let other = pod("other", API_UID, "10.42.0.9", "n1", json!({"app": "other"}));
    let api = pod(
        "api",
        "99999999-8888-7777-6666-555555555555",
        "10.42.1.3",
        "n2",
        json!({"app": "api"}),
    );
    let prog = compile_netpol(
        &pods(vec![web.clone(), other, api]),
        &policies(
            json!([{"metadata": {"name": "web-ing", "namespace": "default"},
            "spec": {"podSelector": {"matchLabels": {"app": "web"}},
                     "ingress": [{"from": [{"podSelector": {"matchLabels": {"app": "api"}}}],
                                  "ports": [{"protocol": "TCP", "port": 8080}]}]}}]),
        ),
        &nss(json!({"items": [{"metadata": {"name": "default"}}]})),
        "n1",
    );
    assert_eq!(
        rules_of(&prog, WEB_CHAIN_I),
        vec![
            "-m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT".to_string(),
            "-s 10.42.1.3/32 -p tcp --dport 8080 -j ACCEPT".to_string(),
            "-j REJECT".to_string(),
        ]
    );
    // `other` is on n1 but not selected: only the dispatch RETURN exists.
    assert_eq!(prog.chains.len(), 2); // dispatch + web I chain
    let _ = web;
}

/// NP3 shape: egress to an ipBlock with `except`; policyTypes defaulting
/// (no policyTypes => Ingress only... but egress rules ADD Egress).
#[test]
fn egress_ipblock_and_defaulting() {
    let web = pod("web", WEB_UID, "10.42.0.5", "n1", json!({"app": "web"}));
    let prog = compile_netpol(
        &pods(vec![web]),
        &policies(json!([{"metadata": {"name": "eg", "namespace": "default"},
            "spec": {"podSelector": {},
                     "egress": [{"to": [{"ipBlock": {"cidr": "10.0.0.0/8",
                                                     "except": ["10.1.0.0/16"]}}]}]}}])),
        &nss(json!({"items": [{"metadata": {"name": "default"}}]})),
        "n1",
    );
    // defaulting: egress rules present => BOTH directions policed
    let egress_chain = "INIT-PRO-NPOL-E111111112222";
    let egress = rules_of(&prog, egress_chain);
    // 10.0.0.0/8 minus 10.1.0.0/16 => canonical CIDR split around the hole
    let accepts: Vec<&String> = egress.iter().filter(|l| l.starts_with("-d ")).collect();
    assert_eq!(accepts.len(), 8);
    assert_eq!(
        accepts.iter().map(|l| l.as_str()).collect::<Vec<_>>(),
        vec![
            "-d 10.0.0.0/16 -j ACCEPT",
            "-d 10.128.0.0/9 -j ACCEPT",
            "-d 10.16.0.0/12 -j ACCEPT",
            "-d 10.2.0.0/15 -j ACCEPT",
            "-d 10.32.0.0/11 -j ACCEPT",
            "-d 10.4.0.0/14 -j ACCEPT",
            "-d 10.64.0.0/10 -j ACCEPT",
            "-d 10.8.0.0/13 -j ACCEPT",
        ]
    );
    assert_eq!(egress.last().unwrap(), "-j REJECT");
    // ingress default-isolated too (policyTypes defaulted to both)
    assert!(prog.chains.contains_key(WEB_CHAIN_I));
    // dispatch gained the source match for egress
    let dispatch = rules_of(&prog, DISPATCH_CHAIN);
    assert!(dispatch.contains(&format!("-s 10.42.0.5/32 -j {egress_chain}")));
}

/// A rule with NO peers allows all addresses (upstream); ports-less
/// rules allow every port/protocol.
#[test]
fn peerless_rule_allows_all() {
    let web = pod("web", WEB_UID, "10.42.0.5", "n1", json!({}));
    let prog = compile_netpol(
        &pods(vec![web]),
        &policies(
            json!([{"metadata": {"name": "open", "namespace": "default"},
            "spec": {"podSelector": {}, "ingress": [{"ports": [
                {"protocol": "UDP", "port": 53}]}]}}]),
        ),
        &nss(json!({"items": [{"metadata": {"name": "default"}}]})),
        "n1",
    );
    assert_eq!(
        rules_of(&prog, WEB_CHAIN_I),
        vec![
            "-m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT".to_string(),
            "-p udp --dport 53 -j ACCEPT".to_string(),
            "-j REJECT".to_string(),
        ]
    );
}

/// S53 (Q64 review P1-①): an unknown `protocol` value (admission rejects
/// SCTP, but a stale/racy object can still reach the keeper) is SKIPPED
/// fail-closed — that port gains NO accidental tcp allow, while the TCP
/// entry in the same policy still compiles its allow.
#[test]
fn unknown_protocol_port_skipped_fail_closed() {
    let web = pod("web", WEB_UID, "10.42.0.5", "n1", json!({}));
    let prog = compile_netpol(
        &pods(vec![web]),
        &policies(
            json!([{"metadata": {"name": "mixed", "namespace": "default"},
            "spec": {"podSelector": {}, "ingress": [{"ports": [
                {"protocol": "SCTP", "port": 81},
                {"protocol": "TCP", "port": 8080}]}]}}]),
        ),
        &nss(json!({"items": [{"metadata": {"name": "default"}}]})),
        "n1",
    );
    let rules = rules_of(&prog, WEB_CHAIN_I);
    assert_eq!(
        rules,
        vec![
            "-m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT".to_string(),
            "-p tcp --dport 8080 -j ACCEPT".to_string(),
            "-j REJECT".to_string(),
        ]
    );
    // the SCTP port must not sneak through as a tcp allow (fail-closed)
    assert!(!rules.iter().any(|l| l.contains("--dport 81")));
}

/// Q52 exclusions: hostNetwork pods and pods without a podIP are never
/// policed; pods on other nodes are not this node's problem.
#[test]
fn exclusions_and_foreign_nodes() {
    let hostnet = {
        let mut p = pod(
            "h",
            "ffffffffeeeeddddccccbbbbaaaa0000",
            "192.168.1.10",
            "n1",
            json!({}),
        );
        p["spec"]["hostNetwork"] = json!(true);
        p
    };
    let pending = {
        let mut p = pod("p", "0123456789abcdef0123456789abcdef", "", "n1", json!({}));
        p.as_object_mut().unwrap().remove("status");
        p
    };
    let foreign = pod(
        "f",
        "12345678123456781234567812345678",
        "10.42.9.9",
        "n2",
        json!({}),
    );
    let prog = compile_netpol(
        &pods(vec![hostnet, pending, foreign]),
        &policies(json!([{"metadata": {"name": "all", "namespace": "default"},
            "spec": {"podSelector": {}}}])),
        &nss(json!({"items": [{"metadata": {"name": "default"}}]})),
        "n1",
    );
    // nothing policed on n1: the dispatch chain holds only its RETURN
    assert_eq!(
        rules_of(&prog, DISPATCH_CHAIN),
        vec!["-j RETURN".to_string()]
    );
    assert_eq!(prog.chains.len(), 1);
}

/// namespaceSelector peers reach across namespaces (empty selector =
/// every namespace); the match uses namespace LABELS, not names.
#[test]
fn namespace_selector_peer() {
    let web = pod("web", WEB_UID, "10.42.0.5", "n1", json!({"app": "web"}));
    let tenant = {
        let mut p = pod(
            "t",
            "abababababababababababababababab",
            "10.42.2.7",
            "n2",
            json!({"role": "db"}),
        );
        p["metadata"]["namespace"] = json!("tenant-a");
        p
    };
    let prog = compile_netpol(
        &pods(vec![web, tenant]),
        &policies(json!([{"metadata": {"name": "x", "namespace": "default"},
            "spec": {"podSelector": {},
                     "ingress": [{"from": [{"namespaceSelector": {"matchLabels": {"tier": "gold"}}}]}]}}])),
        &nss(json!({"items": [
            {"metadata": {"name": "default"}},
            {"metadata": {"name": "tenant-a", "labels": {"tier": "gold"}}},
        ]})),
        "n1",
    );
    assert_eq!(
        rules_of(&prog, WEB_CHAIN_I),
        vec![
            "-m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT".to_string(),
            "-s 10.42.2.7/32 -j ACCEPT".to_string(),
            "-j REJECT".to_string(),
        ]
    );
}

/// Round-4 (09-2) benchmark: 500 pods (250 local on n1) across 10 namespaces
/// and 50 NetworkPolicies with podSelector, namespaceSelector, and ipBlock
/// rules. Compares O(N_local * P * R * N_cluster) per-pod recomputation vs
/// per-namespace policy precompilation + label inverted indexing.
#[test]
#[ignore = "benchmark; run with --ignored --nocapture"]
fn bench_netpol_compile_500_pods_50_policies() {
    use std::time::Instant;

    let mut pod_items = Vec::with_capacity(500);
    for i in 0..500usize {
        let ns = format!("ns-{}", i % 10);
        let node = if i % 2 == 0 { "n1" } else { "n2" };
        let tier = match i % 3 {
            0 => "web",
            1 => "api",
            _ => "db",
        };
        pod_items.push(json!({
            "metadata": {
                "name": format!("pod-{i:04}"),
                "namespace": ns,
                "uid": format!("{i:012x}-0000-0000-0000-000000000000"),
                "labels": {
                    "app": format!("svc-{}", i % 5),
                    "tier": tier,
                    "env": "prod"
                }
            },
            "spec": { "nodeName": node },
            "status": { "podIP": format!("10.42.{}.{}", i / 250, (i % 250) + 1) }
        }));
    }
    let pods_val = pods(pod_items);

    let ns_items: Vec<Value> = (0..10usize)
        .map(|i| {
            json!({
                "metadata": {
                    "name": format!("ns-{i}"),
                    "labels": { "team": format!("team-{}", i % 3), "tier": if i % 2 == 0 { "gold" } else { "silver" } }
                }
            })
        })
        .collect();
    let nss_val = nss(json!({ "items": ns_items }));

    let mut pol_items = Vec::with_capacity(50);
    for ns_idx in 0..10usize {
        let ns = format!("ns-{ns_idx}");
        for k in 0..5usize {
            let selector = if k == 0 {
                json!({})
            } else {
                json!({ "matchLabels": { "app": format!("svc-{k}") } })
            };
            pol_items.push(json!({
                "metadata": { "name": format!("pol-{ns_idx}-{k}"), "namespace": ns },
                "spec": {
                    "podSelector": selector,
                    "policyTypes": ["Ingress", "Egress"],
                    "ingress": [
                        {
                            "from": [
                                { "podSelector": { "matchLabels": { "tier": "web" } } },
                                { "namespaceSelector": { "matchLabels": { "tier": "gold" } },
                                  "podSelector": { "matchLabels": { "tier": "api" } } }
                            ],
                            "ports": [
                                { "protocol": "TCP", "port": 8080 },
                                { "protocol": "TCP", "port": 8443 }
                            ]
                        }
                    ],
                    "egress": [
                        {
                            "to": [
                                { "podSelector": { "matchLabels": { "tier": "db" } } },
                                { "ipBlock": { "cidr": "10.96.0.0/16", "except": ["10.96.1.0/24"] } }
                            ],
                            "ports": [{ "protocol": "TCP", "port": 5432 }]
                        }
                    ]
                }
            }));
        }
    }
    let pols_val = policies(Value::Array(pol_items));

    let sample = compile_netpol(&pods_val, &pols_val, &nss_val, "n1");
    let chain_count = sample.chains.len();
    let total_rules: usize = sample.chains.values().map(|v| v.len()).sum();

    let iters = 10usize;
    let t0 = Instant::now();
    for _ in 0..iters {
        let prog = compile_netpol(&pods_val, &pols_val, &nss_val, "n1");
        assert_eq!(prog.chains.len(), chain_count);
    }
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    println!(
        "BENCH_JSON: {{\"bench\":\"netpol_compile_500_50\",\"iters\":{iters},\"chains\":{chain_count},\"total_rules\":{total_rules},\"elapsed_ms\":{elapsed_ms:.3}}}"
    );
}

/// Bug B37: `endPort` port ranges compile to `--dport <port>:<endPort>`,
/// `endPort == port` simplifies to `--dport <port>`, and invalid `endPort`
/// (`< port`, `> 65535`, or non-integer) is skipped fail-closed. Also verifies
/// missing `metadata.namespace` defaults to `"default"`.
#[test]
fn end_port_ranges_and_fail_closed_invalid_end_port() {
    let mut web = pod("web", WEB_UID, "10.42.0.5", "n1", json!({"app": "web"}));
    web["metadata"].as_object_mut().unwrap().remove("namespace");
    let prog = compile_netpol(
        &pods(vec![web]),
        &policies(json!([{
            "metadata": {"name": "ranges"},
            "spec": {
                "podSelector": {"matchLabels": {"app": "web"}},
                "ingress": [{
                    "ports": [
                        {"protocol": "TCP", "port": 8000, "endPort": 8010},
                        {"protocol": "UDP", "port": 5300, "endPort": 5300},
                        {"protocol": "TCP", "port": 9000, "endPort": 8999},
                        {"protocol": "TCP", "port": 9100, "endPort": 70000},
                        {"protocol": "TCP", "port": 9200, "endPort": "bad"}
                    ]
                }]
            }
        }])),
        &nss(json!({"items": [{"metadata": {"name": "default"}}]})),
        "n1",
    );
    assert_eq!(
        rules_of(&prog, WEB_CHAIN_I),
        vec![
            "-m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT".to_string(),
            "-p tcp --dport 8000:8010 -j ACCEPT".to_string(),
            "-p udp --dport 5300 -j ACCEPT".to_string(),
            "-j REJECT".to_string(),
        ]
    );
}
