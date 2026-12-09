//! `objects.rs` unit cases (file size limit): pod key/node/uid/deleted
//! readers, `pod_view` (containers, probes, restart policy, annotations,
//! tombstones), the pod status stub, the Node object + lease renewal.

use super::*;
use crate::probes::ProbeHandler;

fn pod(ns: &str, name: &str, node: &str) -> Value {
    json!({
        "metadata": {"name": name, "namespace": ns, "uid": format!("uid-{name}"), "resourceVersion": "7"},
        "spec": {"nodeName": node, "containers": [
            {"name": "c1", "image": "img:1", "command": ["/bin/c1"], "args": ["--flag"]},
            {"name": "c2", "image": "img:2"},
        ]},
    })
}

#[test]
fn key_node_uid_deleted() {
    let p = pod("ns1", "web", "n1");
    assert_eq!(pod_key(&p).as_deref(), Some("ns1/web"));
    assert_eq!(pod_node(&p).as_deref(), Some("n1"));
    assert_eq!(pod_uid(&p), "uid-web");
    assert!(!pod_deleted(&p));
    let mut d = p.clone();
    d["metadata"]["deletionTimestamp"] = json!("2026-08-16T00:00:00Z");
    assert!(pod_deleted(&d));
}

#[test]
fn key_defaults_namespace_and_uid_is_synthesized() {
    let p = json!({"metadata": {"name": "solo"}, "spec": {}});
    assert_eq!(pod_key(&p).as_deref(), Some("default/solo"));
    assert_eq!(pod_uid(&p), "no-uid-default/solo");
    assert_eq!(pod_node(&p), None);
    assert_eq!(pod_key(&json!({})), None);
}

/// Second-round review: the status body carries the pod's uid so the
/// apiserver's UID fence can reject a write meant for a previous same-name
/// incarnation; a synthesized (apiserver-less) uid is omitted, never sent
/// as a foreign identity that would 409 every status write.
#[test]
fn pod_stub_carries_the_real_uid_only() {
    let v = pod_view(&pod("ns1", "web", "n1")).unwrap();
    let stub = pod_stub(&v);
    assert_eq!(stub["kind"], "Pod");
    assert_eq!(stub["apiVersion"], "v1");
    assert_eq!(
        stub["metadata"],
        json!({"name": "web", "namespace": "ns1", "uid": "uid-web"})
    );
    assert_eq!(wire_uid(&v), Some("uid-web"));
    let solo = pod_view(&json!({"metadata": {"name": "solo"}, "spec": {}})).unwrap();
    assert_eq!(wire_uid(&solo), None);
    assert_eq!(
        pod_stub(&solo)["metadata"],
        json!({"name": "solo", "namespace": "default"})
    );
}

#[test]
fn containers_are_parsed_tolerantly() {
    let cs = pod_containers(&pod("d", "p", "n"));
    assert_eq!(cs.len(), 2);
    assert_eq!(cs[0].name, "c1");
    assert_eq!(cs[0].image, "img:1");
    assert_eq!(cs[0].command, vec!["/bin/c1"]);
    assert_eq!(cs[0].args, vec!["--flag"]);
    assert_eq!(cs[1].args, Vec::<String>::new());
    // Nameless rows and non-string entries are skipped, not fatal.
    let messy = json!({"spec": {"containers": [
        {"image": "no-name"},
        {"name": "ok", "image": "i", "command": ["a", 42]},
    ]}});
    let cs = pod_containers(&messy);
    assert_eq!(cs.len(), 1);
    assert_eq!(cs[0].command, vec!["a"]);
    assert!(pod_containers(&json!({})).is_empty());
}

#[test]
fn image_pull_policy_is_resolved_at_parse_time() {
    // Sprint 20 S3 (T4.2 Scope B): upstream defaulting applied when the
    // field is absent — no tag or `latest` -> Always, any other tag ->
    // IfNotPresent; explicit values pass through untouched.
    let p = json!({"metadata": {"name": "p", "namespace": "d"}, "spec": {"containers": [
        {"name": "no-tag", "image": "nginx"},
        {"name": "latest", "image": "nginx:latest"},
        {"name": "pinned", "image": "nginx:1.27"},
        {"name": "explicit-never", "image": "nginx:1.27", "imagePullPolicy": "Never"},
        {"name": "explicit-ifnp", "image": "nginx", "imagePullPolicy": "IfNotPresent"},
        {"name": "explicit-always", "image": "nginx:1.27", "imagePullPolicy": "Always"},
        {"name": "registry-port", "image": "localhost:5000/img"},
        {"name": "digest", "image": "img@sha256:abc"},
    ]}});
    let cs = pod_containers(&p);
    let pol = |n: &str| {
        cs.iter()
            .find(|c| c.name == n)
            .unwrap_or_else(|| panic!("container {n}"))
            .image_pull_policy
            .as_str()
    };
    assert_eq!(pol("no-tag"), "Always", "no tag defaults to Always");
    assert_eq!(pol("latest"), "Always", "latest tag defaults to Always");
    assert_eq!(
        pol("pinned"),
        "IfNotPresent",
        "pinned tag defaults to IfNotPresent"
    );
    assert_eq!(pol("explicit-never"), "Never", "explicit Never respected");
    assert_eq!(
        pol("explicit-ifnp"),
        "IfNotPresent",
        "explicit IfNotPresent respected"
    );
    assert_eq!(
        pol("explicit-always"),
        "Always",
        "explicit Always respected"
    );
    assert_eq!(
        pol("registry-port"),
        "Always",
        "a registry port is not a tag"
    );
    assert_eq!(
        pol("digest"),
        "IfNotPresent",
        "digest refs are immutable -> IfNotPresent"
    );
    // Unknown explicit values fall back to the tag derivation.
    let odd = json!({"metadata": {"name": "x"}, "spec": {"containers": [
        {"name": "c", "image": "img:1.2", "imagePullPolicy": "Sometimes"},
    ]}});
    assert_eq!(pod_containers(&odd)[0].image_pull_policy, "IfNotPresent");
}

#[test]
fn view_collects_all_fields() {
    let v = pod_view(&pod("ns1", "web", "n1")).unwrap();
    assert_eq!(v.key, "ns1/web");
    assert_eq!(v.namespace, "ns1");
    assert_eq!(v.name, "web");
    assert_eq!(v.uid, "uid-web");
    assert_eq!(v.containers.len(), 2);
    assert!(!v.deleted);
    assert_eq!(v.marker, "7");
    assert_eq!(v.restart_policy, "Always", "absent restartPolicy defaults");
    assert!(v.annotations.is_empty(), "absent annotations default empty");
    // T4.13 M4 (Q53): metadata.annotations ride along to the sandbox.
    let ann = json!({"metadata": {"name": "a", "annotations": {
        "init-pro.io/stop-grace-seconds": "3", "skipped": 7}},
        "spec": {"containers": [], "nodeName": "n1"}});
    assert_eq!(
        pod_view(&ann).unwrap().annotations,
        BTreeMap::from([("init-pro.io/stop-grace-seconds".into(), "3".into())])
    );
    assert!(pod_view(&json!({})).is_none());
}

#[test]
fn volumes_and_mounts_are_parsed() {
    let p = json!({
        "metadata": {"name": "p", "namespace": "d", "uid": "u"},
        "spec": {
            "volumes": [
                {"name": "cache", "emptyDir": {}},
                {"name": "cfg", "configMap": {"name": "cm1"}},
                {"name": "sec", "secret": {"secretName": "s1"}},
                {"name": "nope", "hostPath": {"path": "/x"}},
                {"image": "no-name"},
            ],
            "containers": [{
                "name": "c", "image": "i",
                "volumeMounts": [
                    {"name": "cache", "mountPath": "/data"},
                    {"name": "cfg", "mountPath": "/etc/cm", "readOnly": true},
                    {"name": "missing-path"},
                ],
            }],
        },
    });
    let v = pod_view(&p).unwrap();
    assert_eq!(v.volumes.len(), 3, "unsupported/nameless volumes skipped");
    assert_eq!(
        v.volumes[0],
        VolumeSpec {
            name: "cache".into(),
            kind: VolumeKind::EmptyDir
        }
    );
    assert_eq!(
        v.volumes[1],
        VolumeSpec {
            name: "cfg".into(),
            kind: VolumeKind::ConfigMap { name: "cm1".into() }
        }
    );
    assert_eq!(
        v.volumes[2],
        VolumeSpec {
            name: "sec".into(),
            kind: VolumeKind::Secret { name: "s1".into() }
        }
    );
    let c = &v.containers[0];
    assert_eq!(c.volume_mounts.len(), 2);
    assert_eq!(
        c.volume_mounts[0],
        VolumeMount {
            name: "cache".into(),
            mount_path: "/data".into(),
            read_only: false
        },
        "readOnly defaults to false"
    );
    assert_eq!(
        c.volume_mounts[1],
        VolumeMount {
            name: "cfg".into(),
            mount_path: "/etc/cm".into(),
            read_only: true
        }
    );
    assert!(pod_volumes(&json!({})).is_empty());
    assert!(pod_containers(&json!({})).is_empty());
}

#[test]
fn nfs_volume_parses_with_read_only_default_false() {
    let p = json!({
        "metadata": {"name": "p", "namespace": "d", "uid": "u"},
        "spec": {"volumes": [
            {"name": "data", "nfs": {"server": "anyhome.default.svc:2049", "path": "/exports/u1"}},
            {"name": "ro", "nfs": {"server": "anyhome", "path": "/exports/ro", "readOnly": true}},
        ]},
    });
    assert_eq!(
        pod_volumes(&p),
        vec![
            VolumeSpec {
                name: "data".into(),
                kind: VolumeKind::Nfs {
                    server: "anyhome.default.svc:2049".into(),
                    path: "/exports/u1".into(),
                    read_only: false,
                },
            },
            VolumeSpec {
                name: "ro".into(),
                kind: VolumeKind::Nfs {
                    server: "anyhome".into(),
                    path: "/exports/ro".into(),
                    read_only: true,
                },
            },
        ],
        "k8s NFSVolumeSource shape; readOnly defaults to false (T-anyhome, Q36)"
    );
}

#[test]
fn nfs_volume_without_server_or_path_is_skipped() {
    let p = json!({
        "metadata": {"name": "p", "namespace": "d", "uid": "u"},
        "spec": {"volumes": [
            {"name": "no-server", "nfs": {"path": "/exports/u1"}},
            {"name": "no-path", "nfs": {"server": "anyhome"}},
            {"name": "empty-server", "nfs": {"server": "", "path": "/x"}},
            {"name": "empty-path", "nfs": {"server": "anyhome", "path": ""}},
            {"name": "ok", "emptyDir": {}},
        ]},
    });
    let vols = pod_volumes(&p);
    assert_eq!(
        vols.iter().map(|v| v.name.as_str()).collect::<Vec<_>>(),
        vec!["ok"],
        "missing/empty server or path -> skipped, same as unsupported kinds"
    );
}

#[test]
fn probes_and_restart_policy_are_parsed() {
    let p = json!({
        "metadata": {"name": "p", "namespace": "d", "uid": "u"},
        "spec": {
            "nodeName": "n",
            "restartPolicy": "OnFailure",
            "containers": [{
                "name": "c",
                "image": "i",
                "startupProbe": {"httpGet": {"path": "/s", "port": 8080}, "failureThreshold": 5},
                "readinessProbe": {"httpGet": {"path": "/r"}},
                "livenessProbe": {"httpGet": {"path": "/l"}, "periodSeconds": 3},
            }],
        },
    });
    let v = pod_view(&p).unwrap();
    assert_eq!(v.restart_policy, "OnFailure");
    let c = &v.containers[0];
    let s = c.startup_probe.as_ref().unwrap();
    match &s.handler {
        ProbeHandler::HttpGet(g) => {
            assert_eq!(g.path, "/s");
            assert_eq!(g.port, 8080);
        }
        other => panic!("expected httpGet startup handler, got {other:?}"),
    }
    assert_eq!(s.failure_threshold, 5);
    match &c.readiness_probe.as_ref().unwrap().handler {
        ProbeHandler::HttpGet(g) => assert_eq!(g.port, 80),
        other => panic!("expected httpGet readiness handler, got {other:?}"),
    }
    assert_eq!(c.liveness_probe.as_ref().unwrap().period_seconds, 3);
    // Unknown restartPolicy values fall back to Always.
    let bad = json!({"metadata": {"name": "x"}, "spec": {"restartPolicy": "Maybe"}});
    assert_eq!(pod_view(&bad).unwrap().restart_policy, "Always");
    // T4.8: tcpSocket/exec handlers parse through pod_view too.
    let tcp = json!({"metadata": {"name": "x"}, "spec": {"containers": [
        {"name": "c", "image": "i", "livenessProbe": {"tcpSocket": {"port": 1}}}
    ]}});
    match &pod_view(&tcp).unwrap().containers[0]
        .liveness_probe
        .as_ref()
        .unwrap()
        .handler
    {
        ProbeHandler::TcpSocket(t) => assert_eq!(t.port, 1),
        other => panic!("expected tcpSocket handler, got {other:?}"),
    }
}

#[test]
fn node_object_shape() {
    let n = node_object(
        "n1",
        "10.0.0.7",
        10250,
        "engine://test",
        "2026-08-16T00:00:00Z",
    );
    assert_eq!(n["apiVersion"], "v1");
    assert_eq!(n["kind"], "Node");
    assert_eq!(n["metadata"]["name"], "n1");
    assert_eq!(n["metadata"]["labels"]["kubernetes.io/hostname"], "n1");
    // T4.2 Scope C (Q31): the relay discovery keys.
    assert_eq!(
        n["metadata"]["annotations"]["init-pro.io/kubelet-port"],
        "10250"
    );
    assert_eq!(n["status"]["capacity"]["pods"], "110");
    // T4.12 (Q49): the caller's runtime version is reported verbatim.
    assert_eq!(
        n["status"]["nodeInfo"]["containerRuntimeVersion"],
        "engine://test"
    );
    assert_eq!(n["status"]["conditions"][0]["type"], "Ready");
    assert_eq!(n["status"]["conditions"][0]["status"], "True");
    assert_eq!(
        n["status"]["conditions"][0]["lastHeartbeatTime"],
        "2026-08-16T00:00:00Z"
    );
    assert_eq!(
        n["status"]["addresses"][0],
        json!({"type": "InternalIP", "address": "10.0.0.7"})
    );
    assert_eq!(
        n["status"]["nodeInfo"]["kubeletVersion"],
        concat!("init-pro-", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn lease_create_and_renew() {
    let l = new_lease("kube-node-lease", "n1", "holder-1", "2026-08-16T00:00:00Z");
    assert_eq!(l["apiVersion"], "coordination.k8s.io/v1");
    assert_eq!(l["kind"], "Lease");
    assert_eq!(l["spec"]["holderIdentity"], "holder-1");
    assert_eq!(l["spec"]["leaseDurationSeconds"], 40);
    assert_eq!(l["spec"]["renewTime"], "2026-08-16T00:00:00Z");
    let mut stored = l.clone();
    stored["metadata"]["resourceVersion"] = json!("42");
    let renewed = renew_lease(&stored, "2026-08-16T00:00:10Z");
    assert_eq!(renewed["spec"]["renewTime"], "2026-08-16T00:00:10Z");
    assert_eq!(renewed["metadata"]["resourceVersion"], "42");
}
