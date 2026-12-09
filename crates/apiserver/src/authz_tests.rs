//! Unit tests for the pure request-info parsing in `authz.rs`
//! (target extraction from method + URI) — split out of `authz.rs`
//! in Sprint 51 to keep that file under the 400-line cap (the
//! `pod_io_tests` precedent).

use axum::http::{Method, Uri};

use crate::authz::*;

fn uri(p: &str) -> Uri {
    p.parse().unwrap()
}

#[test]
fn parses_core_namespaced_paths() {
    let a = parse_target(&Method::GET, &uri("/api/v1/namespaces/default/configmaps"));
    match a {
        Target::Resource(a) => {
            assert_eq!(a.verb, "list");
            assert_eq!(a.resource, "configmaps");
            assert_eq!(a.namespace.as_deref(), Some("default"));
            assert_eq!(a.name, None);
        }
        _ => panic!("resource"),
    }
    let a = parse_target(
        &Method::GET,
        &uri("/api/v1/namespaces/default/configmaps/cm1?watch=1"),
    );
    match a {
        Target::Resource(a) => {
            assert_eq!(a.verb, "watch");
            assert_eq!(a.name.as_deref(), Some("cm1"));
        }
        _ => panic!("resource"),
    }
}

#[test]
fn parses_grouped_and_subresources() {
    let a = parse_target(
        &Method::POST,
        &uri("/apis/apps/v1/namespaces/default/deployments"),
    );
    match a {
        Target::Resource(a) => {
            assert_eq!(a.verb, "create");
            assert_eq!(a.group, "apps");
            assert_eq!(a.resource, "deployments");
        }
        _ => panic!("resource"),
    }
    let a = parse_target(&Method::GET, &uri("/api/v1/namespaces/default/pods/p1/log"));
    match a {
        Target::Resource(a) => {
            assert_eq!(a.resource, "pods");
            assert_eq!(a.subresource.as_deref(), Some("log"));
            assert_eq!(a.name.as_deref(), Some("p1"));
        }
        _ => panic!("resource"),
    }
    let a = parse_target(&Method::PUT, &uri("/api/v1/nodes/n1/status"));
    match a {
        Target::Resource(a) => {
            assert_eq!(a.resource, "nodes");
            assert_eq!(a.verb, "update");
            assert_eq!(a.namespace, None);
        }
        _ => panic!("resource"),
    }
}

#[test]
fn namespaces_item_is_the_resource() {
    let a = parse_target(&Method::GET, &uri("/api/v1/namespaces/default"));
    match a {
        Target::Resource(a) => {
            assert_eq!(a.resource, "namespaces");
            assert_eq!(a.name.as_deref(), Some("default"));
            assert_eq!(a.namespace, None);
        }
        _ => panic!("resource"),
    }
    let a = parse_target(&Method::GET, &uri("/api/v1/namespaces"));
    match a {
        Target::Resource(a) => {
            assert_eq!(a.verb, "list");
            assert_eq!(a.resource, "namespaces");
        }
        _ => panic!("resource"),
    }
}

#[test]
fn discovery_is_non_resource() {
    for p in [
        "/",
        "/api",
        "/apis",
        "/api/v1",
        "/apis/apps/v1",
        "/readyz",
        "/version",
    ] {
        assert!(
            matches!(parse_target(&Method::GET, &uri(p)), Target::NonResource(_)),
            "{p} non-resource"
        );
    }
}

#[test]
fn watch_true_and_titlecase_map_to_watch_verb() {
    for q in ["watch=1", "watch=true", "watch=True"] {
        let u = uri(&format!("/api/v1/namespaces/default/secrets?{q}"));
        match parse_target(&Method::GET, &u) {
            Target::Resource(a) => assert_eq!(a.verb, "watch", "{q}"),
            other => panic!("expected Resource for {q}, got {other:?}"),
        }
    }
}

#[test]
fn tunnel_and_deep_api_paths_are_resource_targets_not_non_resource() {
    for (method, path, expected_verb) in [
        (Method::POST, "/api/v1/nodes/n1/tunnel/register", "create"),
        (Method::GET, "/api/v1/nodes/n1/tunnel/next", "get"),
        (
            Method::POST,
            "/api/v1/nodes/n1/tunnel/responses/r1",
            "create",
        ),
    ] {
        match parse_target(&method, &uri(path)) {
            Target::Resource(a) => {
                assert_eq!(a.verb, expected_verb, "{path}");
                assert_eq!(a.resource, "nodes", "{path}");
                assert_eq!(a.name.as_deref(), Some("n1"), "{path}");
                assert_eq!(a.subresource.as_deref(), Some("tunnel"), "{path}");
                assert_eq!(a.grant_resource(), "nodes/tunnel", "{path}");
                assert_eq!(a.namespace, None, "{path}");
            }
            other => panic!("tunnel path must be Resource, got {other:?}"),
        }
    }
}

#[test]
fn namespace_status_and_finalize_stay_cluster_scoped() {
    for sub in ["status", "finalize"] {
        let path = format!("/api/v1/namespaces/prod/{sub}");
        match parse_target(&Method::PUT, &uri(&path)) {
            Target::Resource(a) => {
                assert_eq!(a.namespace, None, "{path}");
                assert_eq!(a.resource, "namespaces", "{path}");
                assert_eq!(a.name.as_deref(), Some("prod"), "{path}");
                assert_eq!(a.subresource.as_deref(), Some(sub), "{path}");
                assert_eq!(a.grant_resource(), format!("namespaces/{sub}"), "{path}");
            }
            other => panic!("expected cluster-scoped Resource for {path}, got {other:?}"),
        }
    }
}

#[test]
fn subresource_grant_key_separates_base_resource_from_subresource() {
    let pod_exec = match parse_target(
        &Method::POST,
        &uri("/api/v1/namespaces/default/pods/p1/exec"),
    ) {
        Target::Resource(a) => a,
        other => panic!("expected Resource, got {other:?}"),
    };
    assert_eq!(pod_exec.grant_resource(), "pods/exec");

    let base_pods_rule = api::rbac::PolicyRule {
        verbs: vec!["*".into()],
        api_groups: vec!["".into()],
        resources: vec!["pods".into()],
        ..Default::default()
    };
    assert!(!base_pods_rule.grants(
        &pod_exec.verb,
        &pod_exec.group,
        pod_exec.grant_resource().as_ref(),
        pod_exec.name.as_deref(),
    ));

    let explicit_exec_rule = api::rbac::PolicyRule {
        verbs: vec!["create".into()],
        api_groups: vec!["".into()],
        resources: vec!["pods/exec".into()],
        ..Default::default()
    };
    assert!(explicit_exec_rule.grants(
        &pod_exec.verb,
        &pod_exec.group,
        pod_exec.grant_resource().as_ref(),
        pod_exec.name.as_deref(),
    ));
}
