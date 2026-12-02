//! T1.2c — Server-Side Apply field-manager unit tests.
//!
//! Tests the pure-functional SSA algorithm in [`api::apply`] without any HTTP
//! layer. Covers: create-via-apply, update-via-apply, conflict detection,
//! force override, field pruning, and fieldsV1 tree extraction.

use api::apply::{
    apply_object, extract_field_tree, get_managed_fields, set_managed_fields, ApplyOptions,
    Operation,
};
use api::patch::PatchStrategy;
use serde_json::{json, Value};

fn opts(manager: &str) -> ApplyOptions {
    ApplyOptions {
        field_manager: manager.to_string(),
        force: false,
        api_version: "v1".to_string(),
        time: None,
        subresource: None,
    }
}

fn opts_force(manager: &str) -> ApplyOptions {
    ApplyOptions {
        field_manager: manager.to_string(),
        force: true,
        api_version: "v1".to_string(),
        time: None,
        subresource: None,
    }
}

fn strategy() -> PatchStrategy {
    PatchStrategy::kubernetes_defaults()
}

fn live_with_mf(result: &api::apply::ApplyResult) -> Value {
    let mut v = result.value.clone();
    set_managed_fields(&mut v, result.managed_fields.clone());
    v
}

#[test]
fn create_via_apply_seeds_managed_fields() {
    let desired = json!({
        "apiVersion": "v1", "kind": "ConfigMap",
        "metadata": {"name": "cm1"},
        "data": {"key": "value"}
    });
    let r = apply_object(None, &desired, &opts("mgr-a"), &strategy());

    assert!(r.created);
    assert!(r.conflicts.is_empty());
    assert_eq!(r.value["data"]["key"], "value");
    assert_eq!(r.managed_fields.len(), 1);
    let mf = &r.managed_fields[0];
    assert_eq!(mf.manager, "mgr-a");
    assert_eq!(mf.operation, Operation::Apply);
    assert!(mf.fields_v1["f:data"]["f:key"].is_object());
}

#[test]
fn update_via_apply_same_manager_merges() {
    let desired1 = json!({
        "apiVersion": "v1", "kind": "ConfigMap",
        "metadata": {"name": "cm1"},
        "data": {"a": "1"}
    });
    let r1 = apply_object(None, &desired1, &opts("mgr-a"), &strategy());
    let live = live_with_mf(&r1);

    let desired2 = json!({
        "apiVersion": "v1", "kind": "ConfigMap",
        "metadata": {"name": "cm1"},
        "data": {"a": "1", "b": "2"}
    });
    let r2 = apply_object(Some(&live), &desired2, &opts("mgr-a"), &strategy());

    assert!(!r2.created);
    assert!(r2.conflicts.is_empty());
    assert_eq!(r2.value["data"]["a"], "1");
    assert_eq!(r2.value["data"]["b"], "2");
    assert_eq!(r2.managed_fields.len(), 1);
}

#[test]
fn conflict_when_different_manager_owns_field() {
    let desired_a = json!({
        "apiVersion": "v1", "kind": "ConfigMap",
        "metadata": {"name": "cm1"},
        "data": {"key": "a-value"}
    });
    let r1 = apply_object(None, &desired_a, &opts("mgr-a"), &strategy());
    let live = live_with_mf(&r1);

    let desired_b = json!({
        "apiVersion": "v1", "kind": "ConfigMap",
        "metadata": {"name": "cm1"},
        "data": {"key": "b-value"}
    });
    let r2 = apply_object(Some(&live), &desired_b, &opts("mgr-b"), &strategy());

    assert!(!r2.created);
    assert_eq!(r2.conflicts.len(), 1);
    assert_eq!(r2.conflicts[0].manager, "mgr-a");
    assert_eq!(r2.value["data"]["key"], "a-value");
}

#[test]
fn force_steals_ownership() {
    let desired_a = json!({
        "apiVersion": "v1", "kind": "ConfigMap",
        "metadata": {"name": "cm1"},
        "data": {"key": "a-value"}
    });
    let r1 = apply_object(None, &desired_a, &opts("mgr-a"), &strategy());
    let live = live_with_mf(&r1);

    let desired_b = json!({
        "apiVersion": "v1", "kind": "ConfigMap",
        "metadata": {"name": "cm1"},
        "data": {"key": "b-value"}
    });
    let r2 = apply_object(Some(&live), &desired_b, &opts_force("mgr-b"), &strategy());

    assert!(r2.conflicts.is_empty());
    assert_eq!(r2.value["data"]["key"], "b-value");

    let b = r2
        .managed_fields
        .iter()
        .find(|e| e.manager == "mgr-b" && e.operation == Operation::Apply)
        .expect("mgr-b entry");
    assert!(b.fields_v1["f:data"]["f:key"].is_object());

    let a = r2.managed_fields.iter().find(|e| e.manager == "mgr-a");
    if let Some(a) = a {
        assert!(a
            .fields_v1
            .get("f:data")
            .and_then(|d| d.get("f:key"))
            .is_none());
    }
}

#[test]
fn apply_prunes_fields_no_longer_desired() {
    let desired1 = json!({
        "apiVersion": "v1", "kind": "ConfigMap",
        "metadata": {"name": "cm1"},
        "data": {"keep": "1", "drop": "2"}
    });
    let r1 = apply_object(None, &desired1, &opts("mgr-a"), &strategy());
    let live = live_with_mf(&r1);

    let desired2 = json!({
        "apiVersion": "v1", "kind": "ConfigMap",
        "metadata": {"name": "cm1"},
        "data": {"keep": "1"}
    });
    let r2 = apply_object(Some(&live), &desired2, &opts("mgr-a"), &strategy());

    assert!(r2.value["data"].get("drop").is_none());
    assert_eq!(r2.value["data"]["keep"], "1");
}

#[test]
fn different_managers_own_different_fields() {
    let desired_a = json!({
        "apiVersion": "v1", "kind": "ConfigMap",
        "metadata": {"name": "cm1"},
        "data": {"key_a": "a"}
    });
    let r1 = apply_object(None, &desired_a, &opts("mgr-a"), &strategy());
    let live = live_with_mf(&r1);

    let desired_b = json!({
        "apiVersion": "v1", "kind": "ConfigMap",
        "metadata": {"name": "cm1"},
        "data": {"key_b": "b"}
    });
    let r2 = apply_object(Some(&live), &desired_b, &opts("mgr-b"), &strategy());

    assert!(r2.conflicts.is_empty());
    assert_eq!(r2.value["data"]["key_a"], "a");
    assert_eq!(r2.value["data"]["key_b"], "b");
    assert_eq!(r2.managed_fields.len(), 2);
}

#[test]
fn extract_field_tree_containers_by_name() {
    let desired = json!({
        "spec": {
            "containers": [
                {"name": "c1", "image": "nginx"},
                {"name": "c2", "image": "redis"}
            ]
        }
    });
    let tree = extract_field_tree(&desired, &strategy());

    let containers = &tree["f:spec"]["f:containers"];
    assert!(containers["k:{\"name\":\"c1\"}"]["f:image"].is_object());
    assert!(containers["k:{\"name\":\"c2\"}"]["f:image"].is_object());
    assert!(containers["k:{\"name\":\"c1\"}"]["."].is_object());
}

#[test]
fn managed_fields_round_trip_through_json() {
    let desired = json!({"data": {"k": "v"}});
    let r = apply_object(None, &desired, &opts("mgr"), &strategy());
    let mut live = r.value.clone();
    set_managed_fields(&mut live, r.managed_fields.clone());

    let mf = get_managed_fields(&live);
    assert_eq!(mf.len(), 1);
    assert_eq!(mf[0].manager, "mgr");
    assert_eq!(mf[0].operation, Operation::Apply);
    assert!(mf[0].fields_v1["f:data"]["f:k"].is_object());
}

// ---------------------------------------------------------------------------
// Subresource identity: (manager, operation, subresource)
// ---------------------------------------------------------------------------

fn opts_on(manager: &str, subresource: Option<&str>) -> ApplyOptions {
    ApplyOptions {
        field_manager: manager.to_string(),
        force: false,
        api_version: "v1".to_string(),
        time: None,
        subresource: subresource.map(str::to_string),
    }
}

fn entries_of<'a>(
    fields: &'a [api::apply::ManagedFieldEntry],
    manager: &str,
) -> Vec<&'a api::apply::ManagedFieldEntry> {
    fields.iter().filter(|e| e.manager == manager).collect()
}

#[test]
fn subresource_is_an_optional_wire_field() {
    // Main-resource entry: `subresource` is ABSENT on the wire (upstream
    // zero value), exactly like a pre-subresource blob written by an older
    // binary -- which must still deserialize.
    let r = apply_object(None, &json!({"spec": {"a": 1}}), &opts("mgr"), &strategy());
    let mut live = r.value.clone();
    set_managed_fields(&mut live, r.managed_fields.clone());
    assert_eq!(
        live["metadata"]["managedFields"][0].get("subresource"),
        None
    );

    // Status entry: carried on the wire and read back.
    let r = apply_object(
        Some(&live),
        &json!({"status": {"phase": "Running"}}),
        &opts_on("mgr", Some("status")),
        &strategy(),
    );
    let mut live = r.value.clone();
    set_managed_fields(&mut live, r.managed_fields.clone());
    let wire = &live["metadata"]["managedFields"];
    assert_eq!(wire.as_array().unwrap().len(), 2, "two identities: {wire}");
    let status = wire
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["subresource"] == "status")
        .expect("status entry");
    assert!(status["fieldsV1"].get("f:status").is_some(), "{status}");
    let mf = get_managed_fields(&live);
    assert_eq!(mf.iter().filter(|e| e.subresource.is_none()).count(), 1);
    assert_eq!(
        mf.iter()
            .filter(|e| e.subresource.as_deref() == Some("status"))
            .count(),
        1
    );
    // A legacy entry without `subresource` is the main resource.
    let legacy = json!({"manager": "old", "operation": "Apply", "apiVersion": "v1",
                        "fieldsType": "FieldsV1", "fieldsV1": {"f:spec": {}}});
    let parsed: api::apply::ManagedFieldEntry = serde_json::from_value(legacy).unwrap();
    assert_eq!(parsed.subresource, None);
}

#[test]
fn same_manager_main_status_main_keeps_both_ownerships() {
    // 1. main apply owns spec / labels.
    let main = json!({
        "apiVersion": "v1", "kind": "Node",
        "metadata": {"name": "n1", "labels": {"role": "agent"}},
        "spec": {"providerID": "init-pro://worker-1"}
    });
    let r1 = apply_object(None, &main, &opts("kubelet"), &strategy());
    let mut live = live_with_mf(&r1);

    // 2. the SAME manager applies the status subresource: a second entry
    //    (manager, Apply, "status") -- the main entry is NOT replaced.
    let r2 = apply_object(
        Some(&live),
        &json!({"status": {"phase": "Running", "capacity": {"cpu": "8"}}}),
        &opts_on("kubelet", Some("status")),
        &strategy(),
    );
    assert!(r2.conflicts.is_empty(), "{:?}", r2.conflicts);
    live = live_with_mf(&r2);
    assert_eq!(live["spec"]["providerID"], "init-pro://worker-1");
    assert_eq!(live["status"]["phase"], "Running");
    assert_eq!(live["metadata"]["labels"]["role"], "agent");
    let kubelet = entries_of(&r2.managed_fields, "kubelet");
    assert_eq!(kubelet.len(), 2, "main + status identities: {:?}", kubelet);

    // 3. the same manager re-applies the MAIN resource (without status, as
    //    a main apply does): main ownership is refreshed, the status entry
    //    and the status VALUE survive (the pre-fix data loss: the status
    //    apply had overwritten the main entry, and this re-apply then
    //    pruned `f:status` and the main fields it no longer owned).
    let main2 = json!({
        "apiVersion": "v1", "kind": "Node",
        "metadata": {"name": "n1", "labels": {"role": "agent", "zone": "z1"}},
        "spec": {"providerID": "init-pro://worker-1", "unschedulable": false}
    });
    let r3 = apply_object(Some(&live), &main2, &opts("kubelet"), &strategy());
    assert!(r3.conflicts.is_empty(), "{:?}", r3.conflicts);
    assert_eq!(r3.value["spec"]["providerID"], "init-pro://worker-1");
    assert_eq!(r3.value["spec"]["unschedulable"], false);
    assert_eq!(r3.value["metadata"]["labels"]["zone"], "z1");
    assert_eq!(r3.value["metadata"]["labels"]["role"], "agent");
    assert_eq!(r3.value["status"]["phase"], "Running", "status kept");
    assert_eq!(r3.value["status"]["capacity"]["cpu"], "8", "status kept");
    let main_entry = r3
        .managed_fields
        .iter()
        .find(|e| e.manager == "kubelet" && e.subresource.is_none())
        .expect("main entry kept");
    assert!(main_entry.fields_v1.get("f:spec").is_some());
    assert!(
        main_entry.fields_v1.get("f:status").is_none(),
        "never owns status"
    );
    let status_entry = r3
        .managed_fields
        .iter()
        .find(|e| e.manager == "kubelet" && e.subresource.as_deref() == Some("status"))
        .expect("status entry kept");
    assert!(status_entry.fields_v1.get("f:status").is_some());
}

#[test]
fn status_conflicts_force_and_prune_stay_inside_the_subresource() {
    // Manager A owns the main resource; manager B owns the status
    // subresource (the kubelet shape: register, then heartbeat on status).
    let a = apply_object(
        None,
        &json!({"spec": {"providerID": "x"}}),
        &opts("a"),
        &strategy(),
    );
    let mut live = live_with_mf(&a);
    let b = apply_object(
        Some(&live),
        &json!({"status": {"phase": "Running"}}),
        &opts_on("b", Some("status")),
        &strategy(),
    );
    assert!(b.conflicts.is_empty(), "{:?}", b.conflicts);
    live = live_with_mf(&b);

    // Another manager on the SAME subresource conflicts with B, not with A.
    let c = apply_object(
        Some(&live),
        &json!({"status": {"phase": "Ready"}}),
        &opts_on("c", Some("status")),
        &strategy(),
    );
    assert_eq!(c.conflicts.len(), 1);
    assert_eq!(c.conflicts[0].manager, "b");
    assert_eq!(c.conflicts[0].path, "status.phase");

    // Force on the status subresource steals B's status ownership only: A's
    // main entry (and its fields) are untouched.
    let mut force = opts_on("c", Some("status"));
    force.force = true;
    let c = apply_object(
        Some(&live),
        &json!({"status": {"phase": "Ready"}}),
        &force,
        &strategy(),
    );
    assert!(c.conflicts.is_empty());
    assert_eq!(c.value["status"]["phase"], "Ready");
    assert_eq!(c.value["spec"]["providerID"], "x", "main bytes kept");
    assert!(
        entries_of(&c.managed_fields, "a").len() == 1,
        "A's main entry kept"
    );
    assert!(
        entries_of(&c.managed_fields, "b").is_empty(),
        "B disowned on status"
    );
    assert!(
        c.managed_fields
            .iter()
            .filter(|e| e.subresource.is_none())
            .all(|e| e.manager != "c"),
        "a status force never creates a main entry for C"
    );

    // A main-resource re-apply by A prunes only A's MAIN paths: B's status
    // value and ownership survive.
    let a2 = apply_object(
        Some(&live_with_mf(&c)),
        &json!({"spec": {"providerID": "y"}}),
        &opts("a"),
        &strategy(),
    );
    assert!(a2.conflicts.is_empty(), "{:?}", a2.conflicts);
    assert_eq!(
        a2.value["status"]["phase"], "Ready",
        "status survives a main re-apply"
    );
}
