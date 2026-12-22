//! Affinity/toleration matching shared by filters + scores (T3.2, TODO 07-3).
//!
//! All functions are pure over raw JSON (`serde_json::Value`, **Q10**),
//! borrowing labels/selectors without cloning and leveraging `Snapshot`'s
//! precomputed `(label_key, label_val) -> pod_idx` index for O(1) anti-affinity
//! candidate lookup.

use serde_json::Value;

use crate::plugin::{NodeInfo, Snapshot};

static NULL_VALUE: Value = Value::Null;

#[inline]
fn meta_field<'a>(obj: &'a Value, field: &str) -> Option<&'a Value> {
    obj.get("metadata").and_then(|m| m.get(field))
}

#[inline]
fn meta_str<'a>(obj: &'a Value, field: &str) -> Option<&'a str> {
    meta_field(obj, field).and_then(Value::as_str)
}

#[inline]
fn node_labels_ref(node: &Value) -> &Value {
    meta_field(node, "labels").unwrap_or(&NULL_VALUE)
}

#[inline]
fn pod_labels_ref(pod: &Value) -> &Value {
    meta_field(pod, "labels").unwrap_or(&NULL_VALUE)
}

/// `spec.nodeSelector` (plain `{label: value}` map): every entry must be a
/// node label with equal value. An absent/empty selector matches every node.
pub fn node_selector_matches(node: &Value, selector: &Value) -> bool {
    let Some(map) = selector.as_object() else {
        return true;
    };
    let labels = meta_field(node, "labels");
    map.iter().all(|(k, v)| {
        labels
            .and_then(|l| l.get(k))
            .map(|nv| nv == v || (nv.is_string() && v.is_string() && nv.as_str() == v.as_str()))
            .unwrap_or(false)
    })
}

/// Evaluate `matchExpressions` slice directly without allocating wrapper JSON.
fn match_expressions_ok(labels: &Value, exprs: &[Value]) -> bool {
    for e in exprs {
        let key = e.get("key").and_then(Value::as_str).unwrap_or_default();
        let op = e.get("operator").and_then(Value::as_str).unwrap_or("");
        let got = labels.get(key).and_then(Value::as_str);
        let vals = e.get("values").and_then(Value::as_array);
        let ok = match op {
            "In" => match (got, vals) {
                (Some(g), Some(vs)) => vs.iter().any(|x| x.as_str() == Some(g)),
                _ => false,
            },
            "NotIn" => match (got, vals) {
                (Some(g), Some(vs)) => !vs.iter().any(|x| x.as_str() == Some(g)),
                (None, _) => true,
                _ => true,
            },
            "Exists" => got.is_some(),
            "DoesNotExist" => got.is_none(),
            "Gt" => match (
                got.and_then(|g| g.parse::<i64>().ok()),
                vals.and_then(|vs| vs.first())
                    .and_then(Value::as_str)
                    .and_then(|v| v.parse::<i64>().ok()),
            ) {
                (Some(g), Some(v)) => g > v,
                _ => false,
            },
            "Lt" => match (
                got.and_then(|g| g.parse::<i64>().ok()),
                vals.and_then(|vs| vs.first())
                    .and_then(Value::as_str)
                    .and_then(|v| v.parse::<i64>().ok()),
            ) {
                (Some(g), Some(v)) => g < v,
                _ => false,
            },
            _ => false,
        };
        if !ok {
            return false;
        }
    }
    true
}

/// LabelSelector matching against a labels object: `matchLabels` (subset) +
/// `matchExpressions` (`In`/`NotIn`/`Exists`/`DoesNotExist`/`Gt`/`Lt`, ANDed).
pub fn label_selector_matches(labels: &Value, selector: &Value) -> bool {
    if let Some(ml) = selector.get("matchLabels").and_then(Value::as_object) {
        for (k, v) in ml {
            let got = labels.get(k);
            if got
                .map(|g| g != v && g.as_str() != v.as_str())
                .unwrap_or(true)
            {
                return false;
            }
        }
    }
    if let Some(exprs) = selector.get("matchExpressions").and_then(Value::as_array) {
        if !match_expressions_ok(labels, exprs) {
            return false;
        }
    }
    true
}

/// `spec.affinity.nodeAffinity.requiredDuringSchedulingIgnoredDuringExecution`:
/// node passes iff it matches **at least one** `nodeSelectorTerms` entry.
pub fn node_affinity_required_matches(node: &Value, pod: &Value) -> bool {
    let terms = pod
        .get("spec")
        .and_then(|s| s.get("affinity"))
        .and_then(|a| a.get("nodeAffinity"))
        .and_then(|n| n.get("requiredDuringSchedulingIgnoredDuringExecution"))
        .and_then(|r| r.get("nodeSelectorTerms"))
        .and_then(Value::as_array);
    let Some(terms) = terms else { return true };
    if terms.is_empty() {
        return false;
    }
    let labels = node_labels_ref(node);
    terms
        .iter()
        .any(|term| label_selector_matches(labels, term))
}

/// Sum of weights of **matching** `preferred...` nodeAffinity terms.
pub fn node_affinity_preferred_weight(node: &Value, pod: &Value) -> i64 {
    let Some(preferred) = pod
        .get("spec")
        .and_then(|s| s.get("affinity"))
        .and_then(|a| a.get("nodeAffinity"))
        .and_then(|n| n.get("preferredDuringSchedulingIgnoredDuringExecution"))
        .and_then(Value::as_array)
    else {
        return 0;
    };
    let labels = node_labels_ref(node);
    preferred
        .iter()
        .filter(|wt| {
            let term = wt.get("preference").unwrap_or(&NULL_VALUE);
            label_selector_matches(labels, term)
        })
        .map(|wt| wt.get("weight").and_then(Value::as_i64).unwrap_or(0))
        .sum()
}

/// Zero-allocation toleration match against explicit taint parts.
pub fn tolerates_taint_parts(
    toleration: &Value,
    t_key: &str,
    t_value: &str,
    t_effect: &str,
) -> bool {
    let key = toleration.get("key").and_then(Value::as_str).unwrap_or("");
    let op = toleration
        .get("operator")
        .and_then(Value::as_str)
        .unwrap_or("Equal");
    let effect = toleration
        .get("effect")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !effect.is_empty() && effect != t_effect {
        return false;
    }
    if key.is_empty() {
        return op == "Exists";
    }
    if key != t_key {
        return false;
    }
    match op {
        "Exists" => true,
        _ => {
            let v = toleration
                .get("value")
                .and_then(Value::as_str)
                .unwrap_or("");
            v == t_value
        }
    }
}

/// Does one toleration cover one taint? (operator Exists / Equal on key,
/// optional value; `effect: ""` tolerates every effect.)
pub fn tolerates_taint(toleration: &Value, taint: &Value) -> bool {
    let t_key = taint.get("key").and_then(Value::as_str).unwrap_or("");
    let t_effect = taint.get("effect").and_then(Value::as_str).unwrap_or("");
    let t_value = taint.get("value").and_then(Value::as_str).unwrap_or("");
    tolerates_taint_parts(toleration, t_key, t_value, t_effect)
}

/// Are all NoSchedule/NoExecute taints on the node tolerated?
pub fn tolerates_all(pod: &Value, node: &Value) -> bool {
    let Some(taints) = node
        .get("spec")
        .and_then(|s| s.get("taints"))
        .and_then(Value::as_array)
    else {
        return true;
    };
    let tolerations = pod
        .get("spec")
        .and_then(|s| s.get("tolerations"))
        .and_then(Value::as_array);
    taints
        .iter()
        .filter(|t| {
            matches!(
                t.get("effect").and_then(Value::as_str),
                Some("NoSchedule") | Some("NoExecute")
            )
        })
        .all(|t| {
            tolerations
                .map(|a| a.iter().any(|tl| tolerates_taint(tl, t)))
                .unwrap_or(false)
        })
}

/// Namespace scope for a `PodAffinityTerm`: explicit `namespaces` list if
/// non-empty, otherwise default to the scheduling pod's own namespace when both
/// pods declare one (K8s upstream semantics, Bug B18).
fn term_namespace_matches(pod_ns: Option<&str>, term: &Value, other: &Value) -> bool {
    let other_ns = meta_str(other, "namespace").filter(|s| !s.is_empty());
    if let Some(list) = term
        .get("namespaces")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        return other_ns
            .map(|ns| list.iter().any(|v| v.as_str() == Some(ns)))
            .unwrap_or(false);
    }
    match (pod_ns.filter(|s| !s.is_empty()), other_ns) {
        (Some(a), Some(b)) => a == b,
        _ => true,
    }
}

/// Pick the smallest candidate bound-pod slice from `SnapshotIndex::label_kv_pods`
/// when `selector.matchLabels` has at least one string entry; returns `None` to
/// fall back to all bound pods.
fn indexed_candidates<'a>(snap: &'a Snapshot, selector: &Value) -> Option<&'a [usize]> {
    let index = snap.index.as_ref()?;
    let ml = selector.get("matchLabels").and_then(Value::as_object)?;
    let mut best: Option<&'a [usize]> = None;
    for (k, v) in ml {
        let vs = v.as_str()?;
        let slice = match index
            .label_kv_pods
            .get(k.as_str())
            .and_then(|vals| vals.get(vs))
        {
            Some(v) => v.as_slice(),
            None => return Some(&[]),
        };
        if best.map(|b| slice.len() < b.len()).unwrap_or(true) {
            best = Some(slice);
        }
    }
    best
}

/// Anti-affinity required violation (O(1) indexed candidate lookup + namespace
/// scoping + O(1) node topology segment lookup).
pub fn anti_affinity_violated(pod: &Value, info: &NodeInfo, snap: &Snapshot) -> bool {
    let Some(terms) = pod
        .get("spec")
        .and_then(|s| s.get("affinity"))
        .and_then(|a| a.get("podAntiAffinity"))
        .and_then(|p| p.get("requiredDuringSchedulingIgnoredDuringExecution"))
        .and_then(Value::as_array)
    else {
        return false;
    };
    let node_labels = node_labels_ref(&info.node);
    let me = (meta_str(pod, "name"), meta_str(pod, "namespace"));
    for term in terms {
        let Some(topology_key) = term.get("topologyKey").and_then(Value::as_str) else {
            continue;
        };
        let Some(segment) = node_labels.get(topology_key) else {
            return true; // cannot evaluate the term on this node
        };
        let selector = term.get("labelSelector").unwrap_or(&NULL_VALUE);
        if let Some(index) = snap.index.as_ref() {
            let candidates = indexed_candidates(snap, selector).unwrap_or(&index.bound_pods);
            for &p_idx in candidates {
                let other = &snap.pods[p_idx];
                if !term_namespace_matches(me.1, term, other) {
                    continue;
                }
                let other_id = (meta_str(other, "name"), meta_str(other, "namespace"));
                if other_id == me {
                    continue;
                }
                if !label_selector_matches(pod_labels_ref(other), selector) {
                    continue;
                }
                let Some(other_nidx) = index.pod_node_idx[p_idx] else {
                    continue;
                };
                if node_labels_ref(&snap.nodes[other_nidx].node).get(topology_key) == Some(segment)
                {
                    return true;
                }
            }
            continue;
        }
        for other in &snap.pods {
            if !term_namespace_matches(me.1, term, other) {
                continue;
            }
            let other_id = (meta_str(other, "name"), meta_str(other, "namespace"));
            if other_id == me {
                continue;
            }
            if !label_selector_matches(pod_labels_ref(other), selector) {
                continue;
            }
            let Some(other_node_name) = other
                .get("spec")
                .and_then(|s| s.get("nodeName"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            let same_segment = snap
                .node(other_node_name)
                .and_then(|i| node_labels_ref(&i.node).get(topology_key))
                .map(|v| *v == *segment)
                .unwrap_or(false);
            if same_segment {
                return true;
            }
        }
    }
    false
}

/// Count of **soft** anti-affinity conflicts on this node (local-node helper).
pub fn anti_affinity_penalty(pod: &Value, info: &NodeInfo) -> i64 {
    let Some(preferred) = pod
        .get("spec")
        .and_then(|s| s.get("affinity"))
        .and_then(|a| a.get("podAntiAffinity"))
        .and_then(|p| p.get("preferredDuringSchedulingIgnoredDuringExecution"))
        .and_then(Value::as_array)
    else {
        return 0;
    };
    let me = (meta_str(pod, "name"), meta_str(pod, "namespace"));
    let nname = meta_str(&info.node, "name");
    let mut conflicts = 0i64;
    for wt in preferred {
        let Some(term) = wt.get("podAffinityTerm") else {
            continue;
        };
        let selector = term.get("labelSelector").unwrap_or(&NULL_VALUE);
        for other in &info.pods {
            if !term_namespace_matches(me.1, term, other) {
                continue;
            }
            if (meta_str(other, "name"), meta_str(other, "namespace")) == me {
                continue;
            }
            if label_selector_matches(pod_labels_ref(other), selector)
                && other
                    .get("spec")
                    .and_then(|s| s.get("nodeName"))
                    .and_then(Value::as_str)
                    == nname
            {
                conflicts += 1;
            }
        }
    }
    conflicts
}

/// Topology-aware + indexed soft anti-affinity conflict count (Bug B18):
/// honors `topologyKey` across nodes in `snap` when present, using O(1)
/// `label_kv_pods` indexing.
pub fn anti_affinity_penalty_in_snap(pod: &Value, info: &NodeInfo, snap: &Snapshot) -> i64 {
    let Some(preferred) = pod
        .get("spec")
        .and_then(|s| s.get("affinity"))
        .and_then(|a| a.get("podAntiAffinity"))
        .and_then(|p| p.get("preferredDuringSchedulingIgnoredDuringExecution"))
        .and_then(Value::as_array)
    else {
        return 0;
    };
    let Some(index) = snap.index.as_ref() else {
        return anti_affinity_penalty(pod, info);
    };
    let me = (meta_str(pod, "name"), meta_str(pod, "namespace"));
    let node_labels = node_labels_ref(&info.node);
    let nname = meta_str(&info.node, "name");
    let mut conflicts = 0i64;
    for wt in preferred {
        let Some(term) = wt.get("podAffinityTerm") else {
            continue;
        };
        let selector = term.get("labelSelector").unwrap_or(&NULL_VALUE);
        let topology_key = term
            .get("topologyKey")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let segment = topology_key.and_then(|tk| node_labels.get(tk));
        if topology_key.is_some() && segment.is_none() {
            continue;
        }
        let candidates = indexed_candidates(snap, selector).unwrap_or(&index.bound_pods);
        for &p_idx in candidates {
            let other = &snap.pods[p_idx];
            if !term_namespace_matches(me.1, term, other) {
                continue;
            }
            if (meta_str(other, "name"), meta_str(other, "namespace")) == me {
                continue;
            }
            if !label_selector_matches(pod_labels_ref(other), selector) {
                continue;
            }
            let Some(other_nidx) = index.pod_node_idx[p_idx] else {
                continue;
            };
            let matched = match (topology_key, segment) {
                (Some(tk), Some(seg)) => {
                    node_labels_ref(&snap.nodes[other_nidx].node).get(tk) == Some(seg)
                }
                _ => meta_str(&snap.nodes[other_nidx].node, "name") == nname,
            };
            if matched {
                conflicts += 1;
            }
        }
    }
    conflicts
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn node(labels: Value) -> Value {
        json!({"metadata": {"name": "n", "labels": labels}})
    }

    #[test]
    fn node_selector_requires_subset() {
        let n = node(json!({"disk": "ssd", "zone": "z1"}));
        assert!(node_selector_matches(&n, &json!({"disk": "ssd"})));
        assert!(!node_selector_matches(&n, &json!({"disk": "nvme"})));
        assert!(node_selector_matches(&n, &json!({})));
        assert!(node_selector_matches(&n, &Value::Null));
    }

    #[test]
    fn required_node_affinity_ors_terms_and_ands_expressions() {
        let n = node(json!({"disk": "ssd"}));
        let pod = json!({"spec": {"affinity": {"nodeAffinity": {
            "requiredDuringSchedulingIgnoredDuringExecution": {"nodeSelectorTerms": [
                {"matchExpressions": [{"key": "disk", "operator": "In", "values": ["nvme"]}]},
                {"matchExpressions": [{"key": "disk", "operator": "In", "values": ["ssd"]}]},
            ]}
        }}}});
        assert!(node_affinity_required_matches(&n, &pod));
        let only_bad = json!({"spec": {"affinity": {"nodeAffinity": {
            "requiredDuringSchedulingIgnoredDuringExecution": {"nodeSelectorTerms": [
                {"matchExpressions": [{"key": "disk", "operator": "In", "values": ["nvme"]}]}
            ]}
        }}}});
        assert!(!node_affinity_required_matches(&n, &only_bad));
        let empty_terms = json!({"spec": {"affinity": {"nodeAffinity": {
            "requiredDuringSchedulingIgnoredDuringExecution": {"nodeSelectorTerms": []}
        }}}});
        assert!(!node_affinity_required_matches(&n, &empty_terms));
        assert!(node_affinity_required_matches(&n, &json!({"spec": {}})));
    }

    #[test]
    fn preferred_node_affinity_sums_matched_weights() {
        let n = node(json!({"disk": "ssd"}));
        let pod = json!({"spec": {"affinity": {"nodeAffinity": {
            "preferredDuringSchedulingIgnoredDuringExecution": [
                {"weight": 10, "preference": {"matchExpressions": [{"key": "disk", "operator": "In", "values": ["ssd"]}]}},
                {"weight": 90, "preference": {"matchExpressions": [{"key": "disk", "operator": "In", "values": ["nvme"]}]}},
            ]
        }}}});
        assert_eq!(node_affinity_preferred_weight(&n, &pod), 10);
    }

    #[test]
    fn toleration_matrix() {
        let taint = json!({"key": "node.kubernetes.io/not-ready", "effect": "NoSchedule"});
        assert!(tolerates_taint(
            &json!({"key": "node.kubernetes.io/not-ready", "operator": "Exists"}),
            &taint
        ));
        assert!(tolerates_taint(&json!({"operator": "Exists"}), &taint));
        assert!(!tolerates_taint(
            &json!({"key": "other", "operator": "Exists"}),
            &taint
        ));
        let valued = json!({"key": "gpu", "value": "true", "effect": "NoSchedule"});
        assert!(tolerates_taint(
            &json!({"key": "gpu", "operator": "Equal", "value": "true"}),
            &valued
        ));
        assert!(!tolerates_taint(
            &json!({"key": "gpu", "operator": "Equal", "value": "false"}),
            &valued
        ));
        let pod = json!({"spec": {"tolerations": [{"operator": "Exists"}]}});
        let tainted = json!({"metadata": {"name": "n"}, "spec": {"taints": [
            {"key": "a", "effect": "NoSchedule"},
            {"key": "b", "effect": "PreferNoSchedule"},
        ]}});
        assert!(tolerates_all(&pod, &tainted));
    }

    #[test]
    fn anti_affinity_detects_colocated_conflict() {
        use std::sync::Arc;
        let n =
            Arc::new(json!({"metadata": {"name": "n", "labels": {"kubernetes.io/hostname": "n"}}}));
        let existing = Arc::new(json!({
            "metadata": {"name": "web-1", "namespace": "default", "labels": {"app": "web"}},
            "spec": {"nodeName": "n"}
        }));
        let info = NodeInfo {
            node: n.clone(),
            pods: vec![existing.clone()],
            llms: vec![],
        };
        let snap = Snapshot::build(&[existing], &[n], &[]);
        let conflicting = json!({
            "metadata": {"name": "web-2", "namespace": "default"},
            "spec": {"affinity": {"podAntiAffinity": {
                "requiredDuringSchedulingIgnoredDuringExecution": [{
                    "topologyKey": "kubernetes.io/hostname",
                    "labelSelector": {"matchLabels": {"app": "web"}}
                }]
            }}}
        });
        assert!(anti_affinity_violated(&conflicting, &info, &snap));
        let other_app = json!({
            "metadata": {"name": "db-1", "namespace": "default"},
            "spec": {"affinity": {"podAntiAffinity": {
                "requiredDuringSchedulingIgnoredDuringExecution": [{
                    "topologyKey": "kubernetes.io/hostname",
                    "labelSelector": {"matchLabels": {"app": "db"}}
                }]
            }}}
        });
        assert!(!anti_affinity_violated(&other_app, &info, &snap));
    }

    #[test]
    fn node_affinity_supports_gt_and_lt_numeric_operators() {
        let n_big = node(json!({"gpu-mem-gb": "80"}));
        let n_small = node(json!({"gpu-mem-gb": "24"}));
        let pod = json!({"spec": {"affinity": {"nodeAffinity": {
            "requiredDuringSchedulingIgnoredDuringExecution": {"nodeSelectorTerms": [{
                "matchExpressions": [
                    {"key": "gpu-mem-gb", "operator": "Gt", "values": ["40"]},
                    {"key": "gpu-mem-gb", "operator": "Lt", "values": ["128"]}
                ]
            }]}
        }}}});
        assert!(node_affinity_required_matches(&n_big, &pod));
        assert!(!node_affinity_required_matches(&n_small, &pod));
    }

    #[test]
    fn anti_affinity_respects_namespace_and_zone_topology_key() {
        use std::sync::Arc;
        let n1 = Arc::new(
            json!({"metadata": {"name": "n1", "labels": {"zone": "z1", "kubernetes.io/hostname": "n1"}}}),
        );
        let n2 = Arc::new(
            json!({"metadata": {"name": "n2", "labels": {"zone": "z1", "kubernetes.io/hostname": "n2"}}}),
        );
        let other_ns_pod = Arc::new(json!({
            "metadata": {"name": "web-1", "namespace": "other", "labels": {"app": "web"}},
            "spec": {"nodeName": "n1"}
        }));
        let same_ns_pod = Arc::new(json!({
            "metadata": {"name": "api-1", "namespace": "default", "labels": {"app": "api"}},
            "spec": {"nodeName": "n1"}
        }));
        let snap = Snapshot::build(&[other_ns_pod, same_ns_pod], &[n1.clone(), n2.clone()], &[]);

        // Cross-namespace pod must NOT violate default same-namespace anti-affinity.
        let req_web = json!({
            "metadata": {"name": "web-2", "namespace": "default"},
            "spec": {"affinity": {"podAntiAffinity": {
                "requiredDuringSchedulingIgnoredDuringExecution": [{
                    "topologyKey": "kubernetes.io/hostname",
                    "labelSelector": {"matchLabels": {"app": "web"}}
                }]
            }}}
        });
        assert!(!anti_affinity_violated(&req_web, &snap.nodes[0], &snap));

        // Preferred anti-affinity with topologyKey=zone must penalize n2 in same zone z1.
        let pref_api = json!({
            "metadata": {"name": "api-2", "namespace": "default"},
            "spec": {"affinity": {"podAntiAffinity": {
                "preferredDuringSchedulingIgnoredDuringExecution": [{
                    "weight": 50,
                    "podAffinityTerm": {
                        "topologyKey": "zone",
                        "labelSelector": {"matchLabels": {"app": "api"}}
                    }
                }]
            }}}
        });
        assert_eq!(
            anti_affinity_penalty_in_snap(&pref_api, &snap.nodes[1], &snap),
            1
        );
    }
}
