//! DaemonSet controller (TODO **T3.1b**).
//!
//! The Node list is the source of truth: one owned pod per **matching**
//! node, pinned via `spec.nodeName`. Placement predicate (v1 subset):
//! `spec.template.spec.nodeSelector` (a plain map: every entry present in
//! the node's labels -- an absent/empty map matches every node) plus ALL
//! nodeAffinity `nodeSelectorTerms[].matchExpressions` terms (OR across terms,
//! (In/NotIn/Exists/DoesNotExist via [`crate::object::selector_matches`]
//! over a synthesized `{"matchExpressions": [...]}` selector);
//! terminating nodes never match. Reactions: pods on deleted/non-matching
//! nodes are deleted (this IS the node-lifecycle reaction), same-node
//! duplicates keep the lowest name deterministically, and missing
//! placements are created as `<ds>-<rand5>` pods stamped with
//! `pod-template-hash`. Rolling update is the v1 simplification shared
//! with StatefulSet: stale-hash pods are deleted and recreated (no
//! maxSurge/maxUnavailable sequencing, no DaemonSetConditions; the Q-code
//! lands with T3.1b sign-off). Status is write-if-changed via
//! `semantic_eq` (the CAS pattern shared with Deployment/StatefulSet);
//! `numberMisscheduled` is a hard 0 -- we never place on non-matching
//! nodes. JSON-only wire (Q10); in-process storage (Q19).

use std::collections::BTreeSet;
use std::sync::Arc;

use serde_json::{json, Map, Value};
use storage::{Key, KeyPrefix};

use crate::client::Client;
use crate::controllers::{is_terminating, owned_by};
use crate::error::ControllerError;
use crate::id::{add_label, rand_suffix, template_hash};
use crate::object::{
    name, namespace, owner_reference, pod_is_ready, resource_version, selector_matches, semantic_eq,
};

/// Revision label stamped on DaemonSet pods (upstream name).
const TEMPLATE_HASH_LABEL: &str = "pod-template-hash";

/// Reconcile one DaemonSet: placement decision -> deletes -> creates ->
/// status (write-if-changed).
pub async fn reconcile(client: &Arc<dyn Client>, ds: &Value) -> Result<(), ControllerError> {
    reconcile_with_cache(client, ds, None, None).await
}

/// Reconcile one DaemonSet using synced `nodes_cache` and `pods_cache` `OwnerIndex`
/// when available (`O(nodes + owned)` zero-clone).
pub async fn reconcile_with_cache(
    client: &Arc<dyn Client>,
    ds: &Value,
    nodes_cache: Option<&crate::informer::ObjectStore>,
    pods_cache: Option<&crate::informer::ObjectStore>,
) -> Result<(), ControllerError> {
    let ns = namespace(ds).unwrap_or("default");
    let Some(ds_name) = name(ds) else {
        return Ok(()); // unparseable object: nothing to converge
    };
    if is_terminating(ds) {
        return Ok(()); // deletionTimestamp set: GC territory (T3.1b)
    }
    let template = ds.pointer("/spec/template").cloned().unwrap_or(Value::Null);
    if !template.is_object() {
        return Ok(()); // no pod template: inert (upstream validation error)
    }
    let uid = ds
        .pointer("/metadata/uid")
        .and_then(Value::as_str)
        .unwrap_or("");

    let hash = template_hash(&template);
    let short = &hash[..10];

    let matching_nodes: BTreeSet<String> = match nodes_cache.filter(|c| c.has_synced()) {
        Some(cache) => cache
            .list(None)
            .iter()
            .filter(|n| node_matches(n, &template))
            .filter_map(|n| name(n).map(str::to_string))
            .collect(),
        None => client
            .list_shared_entries(&KeyPrefix::new("", "nodes", None))
            .await?
            .iter()
            .map(crate::client::SharedEntry::value)
            .filter(|n| node_matches(n, &template))
            .filter_map(|n| name(n).map(str::to_string))
            .collect(),
    };

    let prefix = KeyPrefix::new("", "pods", Some(ns.to_string()));
    let owned: Vec<Value> = match pods_cache.filter(|c| c.has_synced()) {
        Some(cache) => cache
            .list_owned(ns, "DaemonSet", ds_name)
            .into_iter()
            .filter(|p| !is_terminating(p) && owned_by(p, "DaemonSet", ds_name, uid))
            .map(|p| (*p).clone())
            .collect(),
        None => client
            .list_shared_entries(&prefix)
            .await?
            .into_iter()
            .filter(|e| {
                let p = e.value();
                !is_terminating(p) && owned_by(p, "DaemonSet", ds_name, uid)
            })
            .map(|e| e.value().clone())
            .collect(),
    };
    let (victims, claimed) = placement_victims(&owned, &matching_nodes, short);
    let mut mutated = false;
    for victim in victims {
        client
            .delete(&Key::new("", "pods", ns, victim.as_str()))
            .await?;
        mutated = true;
        tracing::debug!(ds = ds_name, pod = %victim, "deleted daemonset pod");
    }

    for node_name in matching_nodes.difference(&claimed) {
        let pod = pod_body(&template, ns, ds_name, uid, node_name, short);
        let pod_name = name(&pod).unwrap_or_default().to_string();
        match client
            .create(&Key::new("", "pods", ns, pod_name.as_str()), pod)
            .await
        {
            Ok(_) => {
                mutated = true;
                tracing::debug!(ds = ds_name, node = %node_name, "created daemonset pod");
            }
            // Suffix collision: the natural requeue creates the rest.
            Err(e) if e.is_already_exists() => {}
            Err(e) => return Err(e),
        }
    }

    let owned: Vec<Value> = if mutated {
        client
            .list_shared_entries(&prefix)
            .await?
            .into_iter()
            .filter(|e| {
                let p = e.value();
                !is_terminating(p) && owned_by(p, "DaemonSet", ds_name, uid)
            })
            .map(|e| e.value().clone())
            .collect()
    } else {
        owned
    };
    let placed: Vec<&Value> = owned
        .iter()
        .filter(|p| on_matching_node(p, &matching_nodes))
        .collect();
    let desired = matching_nodes.len() as u64;
    let current = placed.len() as u64;
    let ready = placed.iter().filter(|p| pod_is_ready(p)).count() as u64;
    let updated = placed
        .iter()
        .filter(|p| template_hash_label_of(p) == Some(short))
        .count() as u64;
    let observed = ds
        .pointer("/metadata/generation")
        .and_then(Value::as_u64)
        .unwrap_or(1);
    let new_status = json!({
        "currentNumberScheduled": current,
        "numberMisscheduled": 0, // v1: we never place on non-matching nodes
        "desiredNumberScheduled": desired,
        "numberReady": ready,
        "numberAvailable": ready,
        "updatedNumberScheduled": updated,
        "observedGeneration": observed,
    });
    let current_status = ds.get("status").cloned().unwrap_or(json!({}));
    if !semantic_eq(&current_status, &new_status) {
        let mut next = ds.clone();
        next["status"] = new_status;
        let key = Key::new("apps", "daemonsets", ns, ds_name);
        // Conflict propagates: the worker retries against the fresh cache.
        client.update(&key, next, resource_version(ds)).await?;
        tracing::debug!(ds = ds_name, desired, "daemonset status updated");
    }
    Ok(())
}

/// Placement predicate (v1 subset, see the module doc): not terminating +
/// `nodeSelector` subset of the node's labels + first nodeAffinity
/// `matchExpressions` term. An absent/empty constraint matches EVERY node
/// (contrast [`crate::object::selector_matches`], where an empty selector
/// selects nothing).
fn node_matches(node: &Value, template: &Value) -> bool {
    if is_terminating(node) {
        return false; // deleting node: never a placement target
    }
    let spec = template.get("spec");
    if let Some(sel) = spec
        .and_then(|s| s.get("nodeSelector"))
        .filter(|v| v.as_object().is_some_and(|m| !m.is_empty()))
    {
        if !selector_matches(node, sel) {
            return false;
        }
    }
    if let Some(terms) = spec
        .and_then(|s| s.get("affinity"))
        .and_then(|a| a.get("nodeAffinity"))
        .and_then(|na| na.get("requiredDuringSchedulingIgnoredDuringExecution"))
        .and_then(|req| req.get("nodeSelectorTerms"))
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        let labels = node
            .get("metadata")
            .and_then(|m| m.get("labels"))
            .and_then(Value::as_object);
        // K8s OR semantics across nodeSelectorTerms; AND within each term.
        let matched = terms.iter().any(|term| {
            let Some(exprs) = term.get("matchExpressions").and_then(Value::as_array) else {
                return true;
            };
            exprs.iter().all(|expr| node_expr_matches(labels, expr))
        });
        if !matched {
            return false;
        }
    }
    true
}

/// Evaluate one K8s `NodeSelectorRequirement` (`In`/`NotIn`/`Exists`/
/// `DoesNotExist`/`Gt`/`Lt`) against a node's labels.
fn node_expr_matches(labels: Option<&Map<String, Value>>, expr: &Value) -> bool {
    let Some(key) = expr.get("key").and_then(Value::as_str) else {
        return false;
    };
    let Some(op) = expr.get("operator").and_then(Value::as_str) else {
        return false;
    };
    let actual = labels.and_then(|m| m.get(key)).and_then(Value::as_str);
    let values = expr.get("values").and_then(Value::as_array);
    match op {
        "In" => actual
            .is_some_and(|a| values.is_some_and(|vs| vs.iter().any(|v| v.as_str() == Some(a)))),
        "NotIn" => actual
            .is_none_or(|a| !values.is_some_and(|vs| vs.iter().any(|v| v.as_str() == Some(a)))),
        "Exists" => actual.is_some(),
        "DoesNotExist" => actual.is_none(),
        "Gt" | "Lt" => {
            let Some(lhs) = actual.and_then(|s| s.parse::<i64>().ok()) else {
                return false;
            };
            let Some(rhs) = values
                .and_then(|vs| vs.first())
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<i64>().ok())
            else {
                return false;
            };
            if op == "Gt" {
                lhs > rhs
            } else {
                lhs < rhs
            }
        }
        _ => false,
    }
}

/// Pure placement decision (unit-tested): owned pods are examined in name
/// order so the lowest-named pod claims a node; a pod is a VICTIM when its
/// `spec.nodeName` is missing/non-matching, its `pod-template-hash` label
/// is not `short` (rolling update), or its node was already claimed.
fn placement_victims(
    owned: &[Value],
    matching_nodes: &BTreeSet<String>,
    short: &str,
) -> (Vec<String>, BTreeSet<String>) {
    let mut sorted: Vec<&Value> = owned.iter().collect();
    sorted.sort_by_key(|p| name(p).unwrap_or_default().to_string());
    let mut claimed: BTreeSet<String> = BTreeSet::new();
    let mut victims = Vec::new();
    for pod in sorted {
        let Some(pod_name) = name(pod) else { continue };
        let node = pod
            .pointer("/spec/nodeName")
            .and_then(Value::as_str)
            .unwrap_or("");
        let keep = matching_nodes.contains(node)
            && template_hash_label_of(pod) == Some(short)
            && claimed.insert(node.to_string());
        if !keep {
            victims.push(pod_name.to_string());
        }
    }
    (victims, claimed)
}

/// True when the pod is pinned (`spec.nodeName`) to a matching node.
fn on_matching_node(pod: &Value, matching_nodes: &BTreeSet<String>) -> bool {
    pod.pointer("/spec/nodeName")
        .and_then(Value::as_str)
        .map(|n| matching_nodes.contains(n))
        .unwrap_or(false)
}

/// `metadata.labels[pod-template-hash]`, if present.
fn template_hash_label_of(pod: &Value) -> Option<&str> {
    pod.pointer(&format!("/metadata/labels/{TEMPLATE_HASH_LABEL}"))
        .and_then(Value::as_str)
}

/// The pod object for one node: `{ds}-{rand5}` name, template labels +
/// `pod-template-hash`, the template spec with `nodeName` forced to the
/// target node, and the DaemonSet controller ownerReference.
fn pod_body(
    template: &Value,
    ns: &str,
    ds_name: &str,
    uid: &str,
    node: &str,
    short: &str,
) -> Value {
    let pod_name = format!("{ds_name}-{}", rand_suffix(5));
    let mut meta = json!({
        "name": pod_name,
        "namespace": ns,
        "ownerReferences": [owner_reference(ds_name, uid, "DaemonSet", "apps/v1")],
    });
    if let Some(labels) = template
        .pointer("/metadata/labels")
        .filter(|v| v.is_object())
    {
        meta["labels"] = labels.clone();
    }
    // Template annotations propagate into created pods (upstream parity;
    // the host-direct `init-pro.io/rootfs: /` request, T4.15/Q60). Only the
    // annotations key is copied, so the controller-owned metadata above
    // (name/labels/ownerReferences) is never clobbered.
    if let Some(annotations) = template
        .pointer("/metadata/annotations")
        .filter(|v| v.is_object() && !v.as_object().is_some_and(Map::is_empty))
    {
        meta["annotations"] = annotations.clone();
    }
    let mut spec = template
        .pointer("/spec")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or(json!({}));
    spec["nodeName"] = json!(node);
    let mut pod = json!({"apiVersion": "v1", "kind": "Pod", "metadata": meta, "spec": spec});
    add_label(&mut pod, TEMPLATE_HASH_LABEL, short);
    pod
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn make_node(labels: Value) -> Value {
        json!({"apiVersion": "v1", "kind": "Node",
               "metadata": {"name": "n1", "labels": labels}})
    }

    fn template_with(selector: Value) -> Value {
        json!({"metadata": {"labels": {"app": "d"}}, "spec": {"nodeSelector": selector}})
    }

    /// Template whose FIRST nodeAffinity term carries `exprs`.
    fn affinity_template(exprs: Value) -> Value {
        json!({"spec": {"affinity": {"nodeAffinity": {
            "requiredDuringSchedulingIgnoredDuringExecution": {
                "nodeSelectorTerms": [{"matchExpressions": exprs}],
            },
        }}}})
    }

    #[test]
    fn node_selector_subset_matching() {
        let node = make_node(json!({"agent": "init-pro", "zone": "a"}));
        let cases = [
            (json!({"agent": "init-pro"}), true), // subset matches
            (json!({"agent": "init-pro", "zone": "a"}), true),
            (json!({"agent": "other"}), false), // wrong value
            (json!({"agent": "init-pro", "gpu": "yes"}), false), // absent key
            (json!({}), true),                  // empty: every node
        ];
        for (sel, want) in cases {
            assert_eq!(node_matches(&node, &template_with(sel)), want);
        }
        // Absent nodeSelector: matches every node (contrast the
        // empty-LabelSelector-selects-nothing rule for Services).
        assert!(node_matches(&node, &json!({"spec": {}})));
    }

    #[test]
    fn node_affinity_match_expressions_subset() {
        let node = make_node(json!({"zone": "a", "gpu": "true"}));
        let expr = |key: &str, op: &str, values: &[&str]| json!([{"key": key, "operator": op, "values": values}]);
        let cases = [
            (expr("zone", "In", &["a", "b"]), true),
            (expr("zone", "In", &["b"]), false),
            (expr("zone", "NotIn", &["b"]), true),
            (expr("zone", "NotIn", &["a"]), false),
            (expr("gpu", "Exists", &[]), true),
            (expr("tpu", "Exists", &[]), false),
            (expr("tpu", "DoesNotExist", &[]), true),
            (expr("gpu", "DoesNotExist", &[]), false),
        ];
        for (exprs, want) in cases {
            assert_eq!(node_matches(&node, &affinity_template(exprs)), want);
        }
    }

    #[test]
    fn terminating_nodes_never_match_and_second_term_rescues_node() {
        let mut n = make_node(json!({"agent": "init-pro"}));
        n["metadata"]["deletionTimestamp"] = json!("2026-08-14T00:00:00Z");
        assert!(!node_matches(
            &n,
            &template_with(json!({"agent": "init-pro"}))
        ));
        // K8s OR semantics across nodeSelectorTerms: a satisfiable second term
        // rescues the node while a node matching neither term is rejected.
        let both = json!({"spec": {"affinity": {"nodeAffinity": {
            "requiredDuringSchedulingIgnoredDuringExecution": {"nodeSelectorTerms": [
                {"matchExpressions": [{"key": "zone", "operator": "In", "values": ["x"]}]},
                {"matchExpressions": [{"key": "zone", "operator": "In", "values": ["a"]}]},
            ]},
        }}}});
        assert!(node_matches(&make_node(json!({"zone": "a"})), &both));
        assert!(!node_matches(&make_node(json!({"zone": "z"})), &both));
    }

    fn owned_pod(pod_name: &str, node: Option<&str>, hash: Option<&str>) -> Value {
        let mut pod = json!({
            "metadata": {"name": pod_name, "ownerReferences": [
                {"kind": "DaemonSet", "name": "ds", "uid": "", "controller": true}]},
            "spec": {},
        });
        if let Some(n) = node {
            pod["spec"]["nodeName"] = json!(n);
        }
        if let Some(h) = hash {
            pod["metadata"]["labels"] = json!({TEMPLATE_HASH_LABEL: h});
        }
        pod
    }

    fn matching(nodes: &[&str]) -> BTreeSet<String> {
        nodes.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn placement_keeps_one_pod_per_node_lowest_name_wins() {
        let owned = vec![
            owned_pod("ds-zzzzz", Some("n1"), Some("aaaaa1111")),
            owned_pod("ds-aaaaa", Some("n1"), Some("aaaaa1111")),
        ];
        let (victims, claimed) = placement_victims(&owned, &matching(&["n1", "n2"]), "aaaaa1111");
        assert_eq!(victims, vec!["ds-zzzzz"]); // highest name is the victim
        assert_eq!(claimed, matching(&["n1"]));
    }

    #[test]
    fn placement_deletes_off_node_and_missing_node_name_pods() {
        let owned = vec![
            owned_pod("ds-a", Some("n1"), Some("aaaaa1111")), // keep
            owned_pod("ds-b", Some("gone"), Some("aaaaa1111")), // node deleted
            owned_pod("ds-c", Some("n9"), Some("aaaaa1111")), // never matched
            owned_pod("ds-d", None, Some("aaaaa1111")),       // unschedulable
        ];
        let (victims, claimed) = placement_victims(&owned, &matching(&["n1"]), "aaaaa1111");
        assert_eq!(victims, vec!["ds-b", "ds-c", "ds-d"]);
        assert_eq!(claimed, matching(&["n1"]));
    }

    #[test]
    fn placement_rolling_update_deletes_stale_template_hash() {
        let owned = vec![
            owned_pod("ds-a", Some("n1"), Some("oldhash0000")),
            owned_pod("ds-b", Some("n2"), None), // no label: also stale
        ];
        let (victims, claimed) = placement_victims(&owned, &matching(&["n1", "n2"]), "newhash1111");
        assert_eq!(victims, vec!["ds-a", "ds-b"]);
        assert!(claimed.is_empty()); // the create path recreates both
    }

    #[test]
    fn pod_body_pins_node_and_stamps_template_hash() {
        let template = json!({
            "metadata": {"labels": {"app": "d"}},
            "spec": {"containers": [{"name": "c", "image": "nginx"}]},
        });
        let pod = pod_body(&template, "default", "ds", "u1", "n1", "abcd1234ef");
        assert!(name(&pod).unwrap_or("").starts_with("ds-"));
        assert_eq!(pod["metadata"]["namespace"], "default");
        assert_eq!(pod["metadata"]["labels"]["app"], "d");
        assert_eq!(pod["metadata"]["labels"][TEMPLATE_HASH_LABEL], "abcd1234ef");
        assert_eq!(pod["spec"]["nodeName"], "n1"); // placement forced
        assert_eq!(pod["spec"]["containers"][0]["image"], "nginx");
        assert_eq!(pod["metadata"]["ownerReferences"][0]["kind"], "DaemonSet");
        assert_eq!(pod["metadata"]["ownerReferences"][0]["controller"], true);
    }

    #[test]
    fn pod_body_propagates_template_annotations_without_clobbering() {
        // Upstream parity + the host-direct request shape (T4.15, Q60):
        // template annotations reach the pod; controller-owned metadata
        // (name/labels/ownerReferences) is never overwritten by them.
        let template = json!({
            "metadata": {
                "labels": {"app": "d"},
                "annotations": {"init-pro.io/rootfs": "/", "team": "ai"},
            },
            "spec": {"containers": [{"name": "c", "image": "nginx"}]},
        });
        let pod = pod_body(&template, "default", "ds", "u1", "n1", "abcd1234ef");
        assert_eq!(pod["metadata"]["annotations"]["init-pro.io/rootfs"], "/");
        assert_eq!(pod["metadata"]["annotations"]["team"], "ai");
        assert_eq!(pod["metadata"]["labels"]["app"], "d");
        assert_eq!(pod["metadata"]["labels"][TEMPLATE_HASH_LABEL], "abcd1234ef");
        assert_eq!(pod["metadata"]["ownerReferences"][0]["kind"], "DaemonSet");
        assert!(name(&pod).unwrap_or("").starts_with("ds-"));

        // A template without annotations creates an unannotated pod.
        let bare = json!({"metadata": {"labels": {"app": "d"}}, "spec": {}});
        let pod = pod_body(&bare, "default", "ds", "u1", "n1", "abcd1234ef");
        assert!(pod["metadata"].get("annotations").is_none());
    }

    #[test]
    fn node_affinity_honors_multiple_terms_or_and_gt_lt() {
        let node = make_node(json!({"zone": "b", "gpus": "8"}));
        let multi_term = json!({"spec": {"affinity": {"nodeAffinity": {
            "requiredDuringSchedulingIgnoredDuringExecution": {
                "nodeSelectorTerms": [
                    {"matchExpressions": [{"key": "zone", "operator": "In", "values": ["a"]}]},
                    {"matchExpressions": [
                        {"key": "zone", "operator": "In", "values": ["b"]},
                        {"key": "gpus", "operator": "Gt", "values": ["4"]},
                        {"key": "gpus", "operator": "Lt", "values": ["16"]},
                    ]},
                ],
            },
        }}}});
        assert!(node_matches(&node, &multi_term));

        let small_node = make_node(json!({"zone": "b", "gpus": "2"}));
        assert!(!node_matches(&small_node, &multi_term));
    }
}
