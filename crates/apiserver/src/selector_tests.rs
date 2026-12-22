use serde_json::json;

use super::*;

fn pod() -> Value {
    json!({
        "metadata": {
            "name": "web-0",
            "namespace": "prod",
            "labels": {"app": "web", "tier": "frontend", "env": "prod"}
        },
        "spec": {"nodeName": "node04"},
        "status": {"phase": "Running"}
    })
}

#[test]
fn label_selector_supports_equality_set_and_existence_ops() {
    let p = pod();
    let f = ObjectFilter::parse(
        Some("app=web,tier==frontend,env!=dev,tier in (frontend, edge),app notin (db, cache),env,!canary"),
        None,
    )
    .unwrap();
    assert!(f.matches(&p));

    let miss = ObjectFilter::parse(Some("app=db"), None).unwrap();
    assert!(!miss.matches(&p));

    let miss_in = ObjectFilter::parse(Some("tier in (backend, db)"), None).unwrap();
    assert!(!miss_in.matches(&p));

    let miss_exists = ObjectFilter::parse(Some("canary"), None).unwrap();
    assert!(!miss_exists.matches(&p));

    let miss_neg = ObjectFilter::parse(Some("!app"), None).unwrap();
    assert!(!miss_neg.matches(&p));
}

#[test]
fn field_selector_matches_dotted_paths_and_missing_as_empty() {
    let p = pod();
    let f = ObjectFilter::parse(
        None,
        Some("metadata.name=web-0,spec.nodeName==node04,status.phase!=Failed"),
    )
    .unwrap();
    assert!(f.matches(&p));

    let unscheduled = json!({"metadata": {"name": "p1"}, "spec": {}});
    let f_empty = ObjectFilter::parse(None, Some("spec.nodeName=")).unwrap();
    assert!(f_empty.matches(&unscheduled));
    assert!(!f_empty.matches(&p));
}

#[test]
fn malformed_selectors_fail_closed() {
    assert!(ObjectFilter::parse(Some("app in (a, b"), None).is_err());
    assert!(ObjectFilter::parse(Some("app in ()"), None).is_err());
    assert!(ObjectFilter::parse(Some("app notin (   )"), None).is_err());
    assert!(ObjectFilter::parse(Some("app badop (a)"), None).is_err());
    assert!(ObjectFilter::parse(Some("=val"), None).is_err());
    assert!(ObjectFilter::parse(None, Some("spec.nodeName")).is_err());
    assert!(ObjectFilter::parse(None, Some("metadata..name=a")).is_err());
}

#[test]
fn matches_entry_evaluates_projected_resource_version() {
    let entry = StoredEntry {
        key: "/registry/pods/prod/web-0".into(),
        value: pod(),
        create_revision: 1,
        mod_revision: 42,
        version: 3,
    };
    assert!(
        ObjectFilter::parse(None, Some("metadata.resourceVersion=42"))
            .unwrap()
            .matches_entry(&entry)
    );
    assert!(
        !ObjectFilter::parse(None, Some("metadata.resourceVersion=042"))
            .unwrap()
            .matches_entry(&entry)
    );
    assert!(
        !ObjectFilter::parse(None, Some("metadata.resourceVersion=+42"))
            .unwrap()
            .matches_entry(&entry)
    );
    assert!(
        ObjectFilter::parse(None, Some("metadata.resourceVersion!=99"))
            .unwrap()
            .matches_entry(&entry)
    );
}
