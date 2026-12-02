//! Unit tests of the pure identity functions (review P2 a / b): split
//! wiring, the single-pair rule and the wind-down resolution order.

use super::*;

fn split(name: &str, backends: Value) -> Value {
    serde_json::json!({
        "metadata": {"name": name},
        "spec": {"backends": backends},
    })
}

#[test]
fn wiring_picks_the_referenced_canary_and_the_heaviest_other_backend() {
    let canaries = vec!["web-canary".to_string()];
    let wired = wiring(
        &split(
            "web",
            serde_json::json!([
                {"service": "web-stable", "weight": 50},
                {"service": "web-canary", "weight": 50}
            ]),
        ),
        &canaries,
    )
    .expect("wired");
    assert_eq!(wired.split, "web");
    assert_eq!(wired.canary, "web-canary");
    assert_eq!(wired.stable, "web-stable");
}

#[test]
fn wiring_ignores_splits_without_a_canary_and_reports_canary_only_splits() {
    let canaries = vec!["web-canary".to_string()];
    assert!(wiring(
        &split(
            "other",
            serde_json::json!([{"service": "web-stable", "weight": 100}])
        ),
        &canaries
    )
    .is_none());
    let only = wiring(
        &split(
            "solo",
            serde_json::json!([{"service": "web-canary", "weight": 100}]),
        ),
        &canaries,
    )
    .expect("wired");
    assert_eq!(only.stable, "", "no stable candidate: never rewritten");
}

#[test]
fn single_names_exactly_one_pair_and_its_split() {
    let mut found = Discovered {
        deployments: vec!["web-canary".into()],
        services: vec!["web-stable-canary".into()],
        splits: Vec::new(),
    };
    let names = found.single().expect("one pair");
    assert_eq!(names.canary_deployment, "web-canary");
    assert_eq!(names.traffic_split, "", "no split found: nothing to reset");
    found.splits.push(SplitWiring {
        split: "web".into(),
        canary: "web-stable-canary".into(),
        stable: "web-stable".into(),
    });
    let names = found.single().expect("one pair + one split");
    assert_eq!(names.traffic_split, "web");
    assert_eq!(names.stable_service, "web-stable");
    found.deployments.push("web-canary-2".into());
    assert!(found.is_ambiguous());
    assert!(found.single().is_none());
}

/// Wind-down identity: the pinned rollout / the marker outrank
/// everything; below them the ONE owned pair still out there beats a
/// renamed spec (the children exist, the spec's names are the next
/// release's); with nothing out there, or two pairs, the spec's names
/// (ownership-checked) are the record.
#[test]
fn resolve_from_keeps_the_pinned_identity_and_never_adopts_a_renamed_spec() {
    let spec = serde_json::json!({
        "spec": {
            "image": {"repository": "team/web", "tag": "v2"},
            "target": {"deployment": "web"},
            "release": {"trafficSplit": "web-2", "stableService": "web-stable-2",
                        "canaryService": "web-stable-2-canary", "canaryDeployment": "web-canary-2"}
        }
    });
    let old_pair = Discovered {
        deployments: vec!["web-canary".into()],
        services: vec!["web-stable-canary".into()],
        splits: vec![SplitWiring {
            split: "web".into(),
            canary: "web-stable-canary".into(),
            stable: "web-stable".into(),
        }],
    };
    let names = resolve_from(&spec, &old_pair).expect("the pair out there");
    assert_eq!(names.traffic_split, "web");
    assert_eq!(names.canary_deployment, "web-canary");

    let names = resolve_from(&spec, &Discovered::default()).expect("the spec's names");
    assert_eq!(names.traffic_split, "web-2");
    assert_eq!(names.canary_deployment, "web-canary-2");

    let mut two_pairs = old_pair.clone();
    two_pairs.deployments.push("web-canary-2".into());
    two_pairs.services.push("web-stable-2-canary".into());
    let names = resolve_from(&spec, &two_pairs).expect("ambiguous: the spec's names");
    assert_eq!(names.traffic_split, "web-2");

    let mut marker = spec.clone();
    marker["status"] = serde_json::json!({"pending": {
        "kind": "rollback", "canaryDeployment": "web-canary", "canaryService": "web-stable-canary",
        "trafficSplit": "web", "stableService": "web-stable"
    }});
    let names = resolve_from(&marker, &two_pairs).expect("the marker's names");
    assert_eq!(names.traffic_split, "web");

    let mut bare = spec.clone();
    bare["spec"]["release"] = serde_json::json!({"steps": 7});
    assert!(resolve_from(&bare, &Discovered::default()).is_none());
}
