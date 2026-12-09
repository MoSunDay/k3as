//! Pure Kubernetes object builders/readers for the kubelet loops (TODO
//! **T4.2**). JSON-only (Q10): everything is `serde_json::Value` accessed
//! through JSON pointers; every function is total and side-effect free so
//! the reconcile core stays unit-testable.

use std::collections::BTreeMap;

use serde_json::{json, Value};

use crate::probes::ProbeSpec;

/// One container of a pod spec (the fields the CRI config needs). Probes
/// are tri-state (T4.8 + G62): `None` = undeclared, `Some` = declared —
/// supported or malformed/unsupported (`ProbeSpec::is_invalid` gates
/// readiness). `volume_mounts` is Sprint 20 S2 (T4.2 Scope B).
/// `image_pull_policy` is Sprint 20 S3: the RESOLVED value ("Always" /
/// "IfNotPresent" / "Never") — absent fields are defaulted at parse time
/// following upstream defaulting (see [`resolve_image_pull_policy`]).
/// `env`/`env_from` are T4.7 (create-time env/envFrom projection; the
/// resolver lives in [`crate::env`], the fetch side in
/// [`crate::env_fetch`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerSpec {
    pub name: String,
    pub image: String,
    pub command: Vec<String>,
    pub args: Vec<String>,
    pub startup_probe: Option<ProbeSpec>,
    pub readiness_probe: Option<ProbeSpec>,
    pub liveness_probe: Option<ProbeSpec>,
    pub volume_mounts: Vec<VolumeMount>,
    pub image_pull_policy: String,
    pub env: Vec<crate::env::EnvVar>,
    pub env_from: Vec<crate::env::EnvFromSource>,
    pub resources: crate::resources::ResourceRequirements,
}

/// One `spec.containers[].volumeMounts[]` entry (Sprint 20 S2). `mountPath`
/// is required; `readOnly` defaults to false. subPath/mountPropagation are
/// deferred (v1 mounts the whole volume dir at `mountPath`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeMount {
    pub name: String,
    pub mount_path: String,
    pub read_only: bool,
}

/// One `spec.volumes[]` entry (Sprint 20 S2). emptyDir, configMap, secret,
/// and nfs are supported (T-anyhome); optional/defaultMode/subPath/CSI
/// volumes are deferred — unsupported entries parse to `None` and are
/// skipped by the sync loop (the CRI create then fails and the cycle
/// retries).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeSpec {
    pub name: String,
    pub kind: VolumeKind,
}

/// Volume kind: configMap references `spec.volumes[].configMap.name`,
/// secret references `spec.volumes[].secret.secretName`, and nfs carries
/// the k8s `NFSVolumeSource` shape (`server`/`path` required, `readOnly`
/// defaulting to false). The in-cluster nfs server is anyhome (Q36): the
/// host dir is bind-mounted from the NFSv3 export via `mount.nfs`
/// (see [`crate::nfs_mount`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VolumeKind {
    EmptyDir,
    ConfigMap {
        name: String,
    },
    Secret {
        name: String,
    },
    Nfs {
        server: String,
        path: String,
        read_only: bool,
    },
}

/// Pod identity + the fields the sync loop consumes. `marker` is the pod's
/// `resourceVersion` at observation time so status writes can skip no-op
/// pods. `restart_policy` is `spec.restartPolicy`, defaulting to "Always".
/// `annotations` carries `metadata.annotations` through to the CRI sandbox
/// config (T4.13 M4, Q53: `init-pro.io/stop-grace-seconds` et al).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PodView {
    pub key: String,
    pub namespace: String,
    pub name: String,
    pub uid: String,
    pub containers: Vec<ContainerSpec>,
    pub volumes: Vec<VolumeSpec>,
    pub deleted: bool,
    pub marker: String,
    pub restart_policy: String,
    pub annotations: BTreeMap<String, String>,
}

/// `"namespace/name"` key; namespace defaults to `"default"`.
pub fn pod_key(pod: &Value) -> Option<String> {
    let name = pod.pointer("/metadata/name")?.as_str()?;
    let ns = pod
        .pointer("/metadata/namespace")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("default");
    Some(format!("{ns}/{name}"))
}

/// The node this pod is scheduled on (`spec.nodeName`), if any.
pub fn pod_node(pod: &Value) -> Option<String> {
    pod.pointer("/spec/nodeName")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Prefix of the uid [`pod_uid`] synthesizes for an object the apiserver
/// left without one. A placeholder is a LOCAL identity (log dirs, sandbox
/// labels); it must never travel back to the apiserver as `metadata.uid`.
pub const SYNTHESIZED_UID_PREFIX: &str = "no-uid-";

/// Stable pod uid; synthesized when the apiserver didn't assign one.
pub fn pod_uid(pod: &Value) -> String {
    pod.pointer("/metadata/uid")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            format!(
                "{SYNTHESIZED_UID_PREFIX}{}",
                pod_key(pod).unwrap_or_default()
            )
        })
}

/// The uid a status write carries for `view`: `None` when it is only the
/// synthesized placeholder (the apiserver treats an absent uid as "no
/// opinion"; a placeholder would read as a foreign incarnation and 409).
pub fn wire_uid(view: &PodView) -> Option<&str> {
    (!view.uid.starts_with(SYNTHESIZED_UID_PREFIX)).then_some(view.uid.as_str())
}

/// True when `metadata.deletionTimestamp` is present (soft delete in flight).
pub fn pod_deleted(pod: &Value) -> bool {
    pod.pointer("/metadata/deletionTimestamp").is_some()
}

/// The upstream default image pull policy for an image reference without an
/// explicit field (k8s `pkg/apis/core/v1` `SetDefaults_Container`): no tag
/// or tag `latest` -> Always, any other tag -> IfNotPresent. A registry
/// port (`localhost:5000/img`) is not a tag; digest refs
/// (`img@sha256:...`) are immutable and default to IfNotPresent (modern
/// upstream behavior).
fn default_image_pull_policy(image: &str) -> String {
    let base = image.rsplit('/').next().unwrap_or(image);
    if base.contains('@') {
        return "IfNotPresent".to_string();
    }
    match base
        .rsplit_once(':')
        .map(|(_, tag)| tag)
        .filter(|t| !t.is_empty())
    {
        Some(tag) if tag != "latest" => "IfNotPresent".to_string(),
        _ => "Always".to_string(),
    }
}

/// Sprint 20 S3: the resolved image pull policy for one container. Explicit
/// `Always`/`IfNotPresent`/`Never` pass through; anything else (upstream
/// would reject it at admission) falls back to [`default_image_pull_policy`].
/// `imagePullSecrets` is explicitly DEFERRED (Sprint 20 / T4.2 card):
/// pulls are unauthenticated until a later sprint.
fn resolve_image_pull_policy(image: &str, explicit: Option<&str>) -> String {
    match explicit {
        Some(p) if matches!(p, "Always" | "IfNotPresent" | "Never") => p.to_string(),
        _ => default_image_pull_policy(image),
    }
}

/// `spec.containers[]` as [`ContainerSpec`]s; malformed rows are skipped.
pub fn pod_containers(pod: &Value) -> Vec<ContainerSpec> {
    let Some(items) = pod.pointer("/spec/containers").and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|c| {
            let name = c.pointer("/name").and_then(Value::as_str)?.to_string();
            if name.is_empty() {
                return None;
            }
            let image = c
                .pointer("/image")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let strings = |p: &str| {
                c.pointer(p)
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default()
            };
            // Tri-state (G62): absent/null = undeclared; a declared probe
            // always parses (malformed/unsupported -> Invalid handler).
            let probe = |p: &str| ProbeSpec::parse_declared(c.pointer(p));
            let image_pull_policy = resolve_image_pull_policy(
                &image,
                c.pointer("/imagePullPolicy").and_then(Value::as_str),
            );
            Some(ContainerSpec {
                name,
                image,
                command: strings("/command"),
                args: strings("/args"),
                startup_probe: probe("/startupProbe"),
                readiness_probe: probe("/readinessProbe"),
                liveness_probe: probe("/livenessProbe"),
                volume_mounts: container_volume_mounts(c),
                image_pull_policy,
                env: crate::env::parse_env(c),
                env_from: crate::env::parse_env_from(c),
                resources: crate::resources::parse_requirements(c),
            })
        })
        .collect()
}

/// `spec.containers[].volumeMounts[]` (Sprint 20 S2): rows without a name
/// or mountPath are skipped, never fatal.
fn container_volume_mounts(c: &Value) -> Vec<VolumeMount> {
    c.pointer("/volumeMounts")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|m| {
                    let name = m.pointer("/name").and_then(Value::as_str)?;
                    let mount_path = m.pointer("/mountPath").and_then(Value::as_str)?;
                    if name.is_empty() || mount_path.is_empty() {
                        return None;
                    }
                    Some(VolumeMount {
                        name: name.to_string(),
                        mount_path: mount_path.to_string(),
                        read_only: m
                            .pointer("/readOnly")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// `spec.volumes[]` (Sprint 20 S2): emptyDir/configMap/secret/nfs kinds
/// (nfs since T-anyhome, Q36); nameless or unsupported entries are
/// skipped, never fatal.
pub fn pod_volumes(pod: &Value) -> Vec<VolumeSpec> {
    let Some(items) = pod.pointer("/spec/volumes").and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|v| {
            let name = v.pointer("/name").and_then(Value::as_str)?;
            if name.is_empty() {
                return None;
            }
            let kind = if v.pointer("/emptyDir").is_some() {
                VolumeKind::EmptyDir
            } else if let Some(cn) = v
                .pointer("/configMap/name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                VolumeKind::ConfigMap {
                    name: cn.to_string(),
                }
            } else if let Some(sn) = v
                .pointer("/secret/secretName")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                VolumeKind::Secret {
                    name: sn.to_string(),
                }
            } else {
                nfs_source(v)?
            };
            Some(VolumeSpec {
                name: name.to_string(),
                kind,
            })
        })
        .collect()
}

/// The `nfs` inline volume source (k8s `NFSVolumeSource`, Q2 shape):
/// `server` + `path` are REQUIRED (missing either -> `None`, skipped like
/// any other unsupported entry); `readOnly` defaults to false.
fn nfs_source(v: &Value) -> Option<VolumeKind> {
    let server = v
        .pointer("/nfs/server")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let path = v
        .pointer("/nfs/path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    Some(VolumeKind::Nfs {
        server: server.to_string(),
        path: path.to_string(),
        read_only: v
            .pointer("/nfs/readOnly")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

/// Reduce one pod JSON object to the fields the sync loop needs. `None`
/// when the object has no usable name.
pub fn pod_view(pod: &Value) -> Option<PodView> {
    let key = pod_key(pod)?;
    let (namespace, name) = key.split_once('/')?;
    let namespace = namespace.to_string();
    let name = name.to_string();
    Some(PodView {
        key,
        namespace,
        name,
        uid: pod_uid(pod),
        containers: pod_containers(pod),
        volumes: pod_volumes(pod),
        deleted: pod_deleted(pod),
        marker: pod
            .pointer("/metadata/resourceVersion")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        restart_policy: pod
            .pointer("/spec/restartPolicy")
            .and_then(Value::as_str)
            .filter(|p| matches!(*p, "Always" | "OnFailure" | "Never"))
            .unwrap_or("Always")
            .to_string(),
        // T4.13 M4 (Q53): pod annotations ride along to the sandbox config
        // (the builtin engine reads `init-pro.io/stop-grace-seconds`).
        annotations: pod
            .pointer("/metadata/annotations")
            .and_then(Value::as_object)
            .map(|map| {
                map.iter()
                    .filter_map(|(k, v)| v.as_str().map(|value| (k.clone(), value.to_string())))
                    .collect()
            })
            .unwrap_or_default(),
    })
}

/// Minimal pod body for status writes. `metadata.uid` rides along
/// (second-round review) so the apiserver's UID fence applies: a status
/// meant for a previous same-name incarnation is rejected (409) instead of
/// landing on the new object. A synthesized ([`pod_uid`]) uid is omitted
/// ("no opinion" at the apiserver).
pub fn pod_stub(view: &PodView) -> Value {
    let mut metadata = json!({"name": view.name, "namespace": view.namespace});
    if let Some(uid) = wire_uid(view) {
        metadata["uid"] = json!(uid);
    }
    json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": metadata,
    })
}

/// The Node object this kubelet registers (deterministic: `now` is passed
/// in, so tests can pin the timestamps).
///
/// T4.2 Scope C (Q31): `status.addresses[InternalIP]` carries
/// [`crate::runner::KubeletConfig::node_ip`] and the metadata annotation
/// `init-pro.io/kubelet-port` carries the local log/exec listener port, so
/// the apiserver relay can dial `ip:port` without extra discovery.
pub fn node_object(
    name: &str,
    node_ip: &str,
    kubelet_port: u16,
    runtime_version: &str,
    now: &str,
) -> Value {
    json!({
        "apiVersion": "v1",
        "kind": "Node",
        "metadata": {
            "name": name,
            "annotations": {
                "init-pro.io/kubelet-port": kubelet_port.to_string(),
            },
            "labels": {
                "kubernetes.io/hostname": name,
                "kubernetes.io/os": "linux",
                "kubernetes.io/arch": "amd64",
            },
        },
        "spec": {},
        "status": {
            "capacity": {"cpu": "4", "memory": "8Gi", "pods": "110"},
            "allocatable": {"cpu": "4", "memory": "8Gi", "pods": "110"},
            "conditions": [{
                "type": "Ready",
                "status": "True",
                "reason": "KubeletReady",
                "message": "init-pro kubelet ready",
                "lastHeartbeatTime": now,
                "lastTransitionTime": now,
            }],
            "addresses": [{"type": "InternalIP", "address": node_ip}],
            "nodeInfo": {
                "kubeletVersion": concat!("init-pro-", env!("CARGO_PKG_VERSION")),
                "containerRuntimeVersion": runtime_version,
                "operatingSystem": "linux",
                "architecture": "amd64",
            },
        },
    })
}

/// A fresh node-lease heartbeat object (`coordination.k8s.io/v1`).
pub fn new_lease(namespace: &str, name: &str, holder: &str, now: &str) -> Value {
    json!({
        "apiVersion": "coordination.k8s.io/v1",
        "kind": "Lease",
        "metadata": {"name": name, "namespace": namespace},
        "spec": {
            "holderIdentity": holder,
            "leaseDurationSeconds": 40,
            "renewTime": now,
        },
    })
}

/// Renew a lease: bump `spec.renewTime`, keep `metadata.resourceVersion`
/// for the CAS PUT.
pub fn renew_lease(lease: &Value, now: &str) -> Value {
    let mut next = lease.clone();
    if let Some(spec) = next.pointer_mut("/spec/renewTime") {
        *spec = Value::String(now.to_string());
    }
    next
}

#[cfg(test)]
#[path = "objects_tests.rs"] // pod/node object cases (file size limit)
mod tests;
