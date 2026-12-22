//! Shared application state + REST routing helpers (TODO **T1.2b**).
//!
//! [`AppState`] carries the served schema + a [`StorageBackend`] and is the
//! single shared state cloned across all axum handler tasks. The helpers here
//! resolve a REST `(group, version, resource)` triple against the schema and
//! shape stored JSON objects with Kubernetes `resourceVersion` bookkeeping:
//! storage owns the revision; the API layer projects `mod_revision` into
//! `metadata.resourceVersion` on the wire (decision **Q10** — JSON-only).

use std::sync::Arc;

use api::{GroupVersionResource, SchemaRegistry, Scope};
use serde_json::Value;
use storage::{Key, KeyPrefix, StorageBackend};

/// Shared, immutable application state: served schema + storage + the
/// advertised server address. Cloned cheaply (inner `Arc`s).
#[derive(Clone)]
pub(crate) struct AppState {
    pub registry: Arc<SchemaRegistry>,
    pub store: Arc<dyn StorageBackend>,
    pub server_address: String,
    /// The anyhome NFS endpoint (`host:port`) behind the per-Pod anyhome
    /// defaulting (T7.5, Q43); `None` = `--disable-anyhome` -> the
    /// annotations are inert and Pod bytes are untouched.
    pub workspace_nfs: Option<String>,
    /// Static-token authentication (T1.3a, Q47); `None` = the default
    /// h2c posture — anonymous, every request passes through unauthenticated.
    pub auth: Option<Arc<crate::authn::TokenAuth>>,
    /// The ClusterIP allocation pool (T4.3 Scope C, Q44): every
    /// non-headless, non-ExternalName Service gets `spec.clusterIP`
    /// allocated from this CIDR at create time. Defaults to the k3s
    /// `10.43.0.0/16`.
    pub(crate) service_cidr: crate::service_ip::ServiceCidr,
    /// Reverse relay tunnel registry (T4.5, Q65): the agent-dialed
    /// long-poll seats + pending relayed kubelet requests, keyed by node
    /// name. Always present (default-on like the embedded registry);
    /// `kubelet_hop` falls back to it only after a DIRECT connect failure.
    pub(crate) tunnels: std::sync::Arc<crate::tunnel_registry::TunnelRegistry>,
    pub(crate) rbac_cache: Arc<crate::authz_cache::RbacCache>,
    pub(crate) wire_cache: Arc<crate::wire_cache::WireJsonCache>,
    pub(crate) collection_index: Arc<crate::collection_index::CollectionIndex>,
    pub(crate) service_alloc: Arc<crate::service_alloc::ServiceAllocCache>,
}

/// A resource resolved from the schema for one REST request.
pub(crate) struct Resolved {
    /// Wire apiVersion, e.g. `"v1"` (core) or `"apps/v1"` (grouped).
    pub api_version: String,
    /// CamelCase kind, e.g. `"ConfigMap"`.
    pub kind: String,
    /// List kind, e.g. `"ConfigMapList"`.
    pub list_kind: String,
    /// Resource scope (namespaced vs cluster).
    pub scope: Scope,
}

/// A REST request location: group/version/resource + optional namespace.
/// `group` is empty for the core (`""`) group.
pub(crate) struct Loc {
    pub group: String,
    pub version: String,
    pub resource: String,
    /// `Some` when the path carried `/namespaces/<ns>/...`.
    pub namespace: Option<String>,
}
impl Loc {
    pub(crate) fn new(
        group: &str,
        version: &str,
        resource: String,
        namespace: Option<String>,
    ) -> Self {
        Self {
            group: group.to_string(),
            version: version.to_string(),
            resource,
            namespace,
        }
    }
}

/// Resolve `(group, version, resource)` -> [`Resolved`]. Returns `None` when
/// the resource is not served (upstream answers 404 for unknown resources).
pub(crate) fn resolve(
    reg: &SchemaRegistry,
    group: &str,
    version: &str,
    resource: &str,
) -> Option<Resolved> {
    let gvr = GroupVersionResource::gvr(group, version, resource);
    let info = reg.get_by_gvr(&gvr)?;
    let api_version = if group.is_empty() {
        version.to_string()
    } else {
        format!("{group}/{version}")
    };
    Some(Resolved {
        api_version,
        kind: info.kind.clone(),
        list_kind: info.list_kind.clone(),
        scope: info.scope,
    })
}

/// Storage key for one namespaced object.
pub(crate) fn namespaced_key(group: &str, resource: &str, namespace: &str, name: &str) -> Key {
    Key::new(group, resource, namespace, name)
}

/// Storage key for one cluster-scoped object (empty namespace).
pub(crate) fn cluster_key(group: &str, resource: &str, name: &str) -> Key {
    Key::new(group, resource, "", name)
}

/// Collection prefix for a list/watch. `namespace = None` = all namespaces.
pub(crate) fn collection_prefix(group: &str, resource: &str, namespace: Option<&str>) -> KeyPrefix {
    KeyPrefix::new(group, resource, namespace.map(str::to_string))
}

/// Read `metadata.generateName` (the POST-create name prefix, upstream parity).
pub(crate) fn object_generate_name(value: &Value) -> Option<&str> {
    value["metadata"]["generateName"]
        .as_str()
        .filter(|n| !n.is_empty())
}

/// Set `metadata.name` on an object (generateName suffixing, before store).
pub(crate) fn set_object_name(value: &mut Value, name: &str) {
    if let Some(obj) = value.as_object_mut() {
        let meta = obj
            .entry("metadata")
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
        if let Some(m) = meta.as_object_mut() {
            m.insert("name".into(), Value::String(name.to_string()));
        }
    }
}

/// Set `metadata.namespace` on an object (before persistence).
pub(crate) fn set_namespace(value: &mut Value, namespace: &str) {
    if let Some(obj) = value.as_object_mut() {
        let meta = obj
            .entry("metadata")
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
        if let Some(m) = meta.as_object_mut() {
            m.insert("namespace".into(), Value::String(namespace.to_string()));
        }
    }
}

/// Set `apiVersion` + `kind` on a stored object (before persistence).
pub(crate) fn set_type_meta(value: &mut Value, api_version: &str, kind: &str) {
    if let Some(obj) = value.as_object_mut() {
        obj.insert("apiVersion".into(), Value::String(api_version.to_string()));
        obj.insert("kind".into(), Value::String(kind.to_string()));
    }
}

/// Project `mod_revision` into `metadata.resourceVersion` (the wire field).
pub(crate) fn set_resource_version(value: &mut Value, mod_revision: u64) {
    let Some(obj) = value.as_object_mut() else {
        return;
    };
    let meta = obj
        .entry("metadata")
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    if let Some(m) = meta.as_object_mut() {
        m.insert(
            "resourceVersion".into(),
            Value::String(mod_revision.to_string()),
        );
    }
}

/// Remove `metadata.resourceVersion` before a raw storage write.
///
/// The RV is a wire-only projection of `mod_revision` (Q10). A patched object
/// carries either the GET projection or the caller's precondition; persisting
/// it would leave a stale RV in the raw blob that a later read-modify-write
/// could mistake for the live revision.
pub(crate) fn strip_resource_version(value: &mut Value) {
    if let Some(meta) = value.get_mut("metadata").and_then(Value::as_object_mut) {
        meta.remove("resourceVersion");
    }
}

/// Read `metadata.name` from a JSON object.
pub(crate) fn object_name(value: &Value) -> Option<String> {
    value
        .get("metadata")?
        .get("name")?
        .as_str()
        .map(str::to_string)
}

/// Read `metadata.namespace` from a JSON object (if present).
pub(crate) fn object_namespace(value: &Value) -> Option<String> {
    value
        .get("metadata")?
        .get("namespace")?
        .as_str()
        .map(str::to_string)
}

/// Shape-check `metadata` (third-round review): the field is optional, but
/// when PRESENT it must be a JSON object. `null` is the JSON zero value (it
/// is removed, so the later stamping / ownership / fence code never trips
/// over it); any other non-object is a client error the caller MUST surface
/// as `400 BadRequest` BEFORE any read or write -- the old path persisted
/// the blob verbatim (an SSA create with `"metadata":"x"` was broadcast
/// without a name or uid).
pub(crate) fn normalize_metadata_shape(value: &mut Value) -> Result<(), String> {
    match value.get("metadata") {
        None => Ok(()),
        Some(m) if m.is_object() => Ok(()),
        Some(Value::Null) => {
            if let Some(obj) = value.as_object_mut() {
                obj.remove("metadata");
            }
            Ok(())
        }
        Some(other) => Err(format!(
            "metadata: Invalid value: {other}: must be an object"
        )),
    }
}

/// `metadata.name` must match the URL name (upstream `checkName`: a body
/// naming a different object is a `400 BadRequest`). An absent / `null` /
/// empty name is "no opinion" -- the caller stamps the URL name.
pub(crate) fn check_url_name(value: &Value, name: &str) -> Result<(), String> {
    match value.pointer("/metadata/name") {
        None | Some(Value::Null) => Ok(()),
        Some(Value::String(s)) if s.is_empty() || s == name => Ok(()),
        Some(Value::String(s)) => Err(format!(
            "the name of the object ({s}) does not match the name on the URL ({name})"
        )),
        Some(other) => Err(format!(
            "metadata.name: Invalid value: {other}: must be a string"
        )),
    }
}

/// `apiVersion` / `kind`, when present, must name the resource served by
/// the request URL (third-round review: a PUT / apply / patch carrying a
/// Service body to a ConfigMap URL was silently retyped and persisted).
/// Absent / `null` / empty fields are defaulted by the caller
/// ([`set_type_meta`]).
pub(crate) fn check_type_meta(value: &Value, api_version: &str, kind: &str) -> Result<(), String> {
    for (field, expected) in [("apiVersion", api_version), ("kind", kind)] {
        match value.get(field) {
            None | Some(Value::Null) => {}
            Some(Value::String(s)) if s.is_empty() || s == expected => {}
            Some(other) => {
                return Err(format!(
                    "{field}: Invalid value: {other}: must be {expected:?} (the resource served \
                     by this URL)"
                ))
            }
        }
    }
    Ok(())
}

/// Default / check `metadata.namespace` against the request namespace: a
/// namespaced path owns the namespace (upstream resets it from the request).
/// An absent / empty body namespace is defaulted from the URI (kubectl
/// replace/apply bodies routinely omit it -- without the default the stored
/// object and its watch event lose `metadata.namespace`, desyncing every
/// informer cache keyed `ns/name`); a different one is a `400 BadRequest`.
pub(crate) fn reconcile_namespace(value: &mut Value, namespace: &str) -> Result<(), String> {
    let body_ns = value
        .pointer("/metadata/namespace")
        .and_then(Value::as_str)
        .unwrap_or("");
    if body_ns.is_empty() {
        set_namespace(value, namespace);
        Ok(())
    } else if body_ns == namespace {
        Ok(())
    } else {
        Err(format!(
            "metadata.namespace: Invalid value: {body_ns}: must match the request namespace \
             {namespace}"
        ))
    }
}

/// Final pre-write identity fence (third-round review): the object about to
/// be persisted MUST carry the URL name and a `metadata.uid` -- both are
/// server-assigned (the name from the URL, the uid on create / carried from
/// the stored object by `deletion::preserve_uid`), so a final object lacking
/// either is a malformed body that slipped past the earlier shape checks,
/// never a valid write. `Err` -> `422 Invalid`, ZERO writes.
pub(crate) fn require_final_identity(value: &Value, name: &str) -> Result<(), String> {
    let got = value
        .pointer("/metadata/name")
        .and_then(Value::as_str)
        .unwrap_or("");
    if got.is_empty() {
        return Err("metadata.name: Invalid value: \"\": a name is required".into());
    }
    if got != name {
        return Err(format!(
            "the name of the object ({got}) does not match the name on the URL ({name})"
        ));
    }
    let uid_blank = match value.pointer("/metadata/uid") {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s.is_empty(),
        Some(_) => false,
    };
    if uid_blank {
        return Err(
            "metadata.uid: Invalid value: \"\": uid is not set on the object (the server assigns \
             it on create)"
                .into(),
        );
    }
    Ok(())
}

/// Read `metadata.resourceVersion` (numeric string) as a CAS revision for a
/// full-body PUT.
///
/// Strict wire typing (review fix): an absent field, `null`, or `""` mean
/// "no precondition"; a non-string JSON value (number, bool, array, object)
/// or a malformed numeric string is a client error the caller MUST surface
/// as `400 Invalid` -- classifying it as `None` would silently turn the
/// replace into an unconditional write. `"0"` stays a *valid* precondition
/// (the storage CAS compares against revision 0, which no live object has,
/// so the PUT answers `409 Conflict`).
pub(crate) fn resource_revision(value: &Value) -> Result<Option<u64>, String> {
    let Some(rv) = value.get("metadata").and_then(|m| m.get("resourceVersion")) else {
        return Ok(None);
    };
    match rv {
        Value::Null => Ok(None),
        Value::String(s) if s.is_empty() => Ok(None),
        Value::String(s) => s.parse::<u64>().map(Some).map_err(|_| {
            format!(
                "metadata.resourceVersion: Invalid value: {s:?}: must be a string holding a \
                 non-negative integer"
            )
        }),
        other => Err(format!(
            "metadata.resourceVersion: Invalid value: {other}: must be a string holding a \
             non-negative integer"
        )),
    }
}

/// Build a per-item storage key from a resolved location, honouring scope.
pub(crate) fn item_key(loc: &Loc, res: &Resolved, name: &str) -> Key {
    match (res.scope.is_namespaced(), loc.namespace.as_deref()) {
        (true, Some(ns)) => namespaced_key(&loc.group, &loc.resource, ns, name),
        _ => cluster_key(&loc.group, &loc.resource, name),
    }
}

/// The error returned when a REST path names a resource that is not served
/// (upstream: `404 the server could not find the requested resource`).
pub(crate) const NOT_FOUND_RESOURCE_MSG: &str = "the server could not find the requested resource";

/// Upstream parity (T4.2 Scope C): every object creation is assigned a
/// `metadata.uid` (k8s generates a UUID on POST / SSA-create). Fills only
/// when absent-or-empty; callers pass the freshly built object before it
/// hits the store. The v1 relay (pod log/exec) and the kubelet log
/// directory layout both key off this uid, so a missing one used to strand
/// the whole data plane.
pub(crate) fn ensure_object_uid(v: &mut Value) {
    let blank = match v.get("metadata").and_then(|m| m.get("uid")) {
        None | Some(Value::Null) => true,
        Some(x) => x.as_str().map(str::is_empty).unwrap_or(false),
    };
    if blank
        && v.get("metadata")
            .map(serde_json::Value::is_object)
            .unwrap_or(false)
    {
        if let Some(m) = v.get_mut("metadata") {
            m["uid"] = Value::String(new_uid());
        }
    }
}

/// Fresh Kubernetes-shaped v4 UUID via the already-pinned `getrandom`
/// (same entropy source as collection.rs `random_suffix`).
fn new_uid() -> String {
    use std::fmt::Write as _;
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).expect("system randomness unavailable");
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let mut out = String::with_capacity(36);
    for (i, x) in b.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        let _ = write!(out, "{x:02x}");
    }
    out
}

#[cfg(test)]
mod uid_tests {
    use super::*;

    #[test]
    fn ensure_object_uid_fills_missing_and_keeps_explicit() {
        let mut v: Value = serde_json::from_str(r#"{"metadata":{"name":"p"},"spec":{}}"#).unwrap();
        ensure_object_uid(&mut v);
        let uid = v.pointer("/metadata/uid").and_then(Value::as_str).unwrap();
        assert_eq!(uid.len(), 36);
        assert_eq!(
            uid.matches('-').count(),
            4,
            "Kubernetes v4 UUID shape expected"
        );

        // Explicit non-empty uid survives untouched.
        let mut kept: Value =
            serde_json::from_str(r#"{"metadata":{"name":"p","uid":"explicit-uid"}}"#).unwrap();
        ensure_object_uid(&mut kept);
        assert_eq!(
            kept.pointer("/metadata/uid").cloned(),
            Some(Value::String("explicit-uid".into()))
        );

        // Null and empty-string uids count as blank (regenerated).
        for raw in [r#"{"metadata":{"uid":null}}"#, r#"{"metadata":{"uid":""}}"#] {
            let mut b: Value = serde_json::from_str(raw).unwrap();
            ensure_object_uid(&mut b);
            assert_eq!(
                b.pointer("/metadata/uid")
                    .and_then(Value::as_str)
                    .unwrap()
                    .len(),
                36
            );
        }

        // No metadata object: leave the body alone (creation validates it).
        let mut none: Value = serde_json::json!({"spec": {}});
        ensure_object_uid(&mut none);
        assert!(none.get("metadata").is_none());
    }
}

#[cfg(test)]
mod shape_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn normalize_metadata_shape_accepts_object_and_null_rejects_other() {
        let mut ok = json!({"metadata": {"name": "a"}, "spec": {}});
        assert_eq!(normalize_metadata_shape(&mut ok), Ok(()));
        assert_eq!(ok["metadata"]["name"], "a");
        let mut null = json!({"metadata": null, "spec": {}});
        assert_eq!(normalize_metadata_shape(&mut null), Ok(()));
        assert!(
            null.get("metadata").is_none(),
            "null is removed (zero value)"
        );
        for raw in [r#""x""#, "5", "[]", "true"] {
            let mut bad: Value = serde_json::from_str(raw).unwrap();
            normalize_metadata_shape(&mut bad).unwrap();
        }
        for raw in [
            r#"{"metadata":"x"}"#,
            r#"{"metadata":[]}"#,
            r#"{"metadata":5}"#,
        ] {
            let mut bad: Value = serde_json::from_str(raw).unwrap();
            let err = normalize_metadata_shape(&mut bad).unwrap_err();
            assert!(err.starts_with("metadata: Invalid value:"), "{err}");
            assert!(err.ends_with("must be an object"), "{err}");
        }
    }

    #[test]
    fn check_url_name_is_no_opinion_on_blank_and_400_on_mismatch() {
        for raw in [
            r#"{}"#,
            r#"{"metadata":{}}"#,
            r#"{"metadata":{"name":null}}"#,
            r#"{"metadata":{"name":""}}"#,
        ] {
            let v: Value = serde_json::from_str(raw).unwrap();
            assert_eq!(check_url_name(&v, "want"), Ok(()), "{raw}");
        }
        let same: Value = serde_json::from_str(r#"{"metadata":{"name":"want"}}"#).unwrap();
        assert_eq!(check_url_name(&same, "want"), Ok(()));
        let other: Value = serde_json::from_str(r#"{"metadata":{"name":"other"}}"#).unwrap();
        assert_eq!(
            check_url_name(&other, "want"),
            Err("the name of the object (other) does not match the name on the URL (want)".into())
        );
        let typed: Value = serde_json::from_str(r#"{"metadata":{"name":7}}"#).unwrap();
        assert!(check_url_name(&typed, "want")
            .unwrap_err()
            .starts_with("metadata.name: Invalid value: 7"));
    }

    #[test]
    fn check_type_meta_defaults_absent_and_rejects_mismatch() {
        for raw in [
            r#"{}"#,
            r#"{"kind":null,"apiVersion":null}"#,
            r#"{"kind":"","apiVersion":"v1"}"#,
            r#"{"kind":"ConfigMap","apiVersion":"v1"}"#,
        ] {
            let v: Value = serde_json::from_str(raw).unwrap();
            assert_eq!(check_type_meta(&v, "v1", "ConfigMap"), Ok(()), "{raw}");
        }
        let kind: Value = serde_json::from_str(r#"{"kind":"Service","apiVersion":"v1"}"#).unwrap();
        assert!(check_type_meta(&kind, "v1", "ConfigMap")
            .unwrap_err()
            .starts_with("kind: Invalid value: \"Service\": must be \"ConfigMap\""));
        let ver: Value = serde_json::from_str(r#"{"kind":"ConfigMap","apiVersion":"v2"}"#).unwrap();
        assert!(check_type_meta(&ver, "v1", "ConfigMap")
            .unwrap_err()
            .starts_with("apiVersion: Invalid value: \"v2\": must be \"v1\""));
        let grouped: Value =
            serde_json::from_str(r#"{"kind":"Role","apiVersion":"rbac.authorization.k8s.io/v1"}"#)
                .unwrap();
        assert_eq!(
            check_type_meta(&grouped, "rbac.authorization.k8s.io/v1", "Role"),
            Ok(())
        );
    }

    #[test]
    fn reconcile_namespace_defaults_or_rejects() {
        let mut v = json!({"metadata": {"name": "a"}});
        assert_eq!(reconcile_namespace(&mut v, "default"), Ok(()));
        assert_eq!(v["metadata"]["namespace"], "default");
        let mut same = json!({"metadata": {"name": "a", "namespace": "default"}});
        assert_eq!(reconcile_namespace(&mut same, "default"), Ok(()));
        let mut other = json!({"metadata": {"name": "a", "namespace": "other"}});
        assert!(reconcile_namespace(&mut other, "default")
            .unwrap_err()
            .starts_with(
            "metadata.namespace: Invalid value: other: must match the request namespace default"
        ));
    }

    #[test]
    fn require_final_identity_needs_url_name_and_uid() {
        let ok = json!({"metadata": {"name": "n", "uid": "u"}});
        assert_eq!(require_final_identity(&ok, "n"), Ok(()));
        let no_name = json!({"metadata": {"uid": "u"}});
        assert!(require_final_identity(&no_name, "n")
            .unwrap_err()
            .starts_with("metadata.name: Invalid value"));
        let other_name = json!({"metadata": {"name": "m", "uid": "u"}});
        assert!(require_final_identity(&other_name, "n")
            .unwrap_err()
            .starts_with("the name of the object (m)"));
        for raw in [
            r#"{"metadata":{"name":"n"}}"#,
            r#"{"metadata":{"name":"n","uid":null}}"#,
            r#"{"metadata":{"name":"n","uid":""}}"#,
        ] {
            let v: Value = serde_json::from_str(raw).unwrap();
            assert!(
                require_final_identity(&v, "n")
                    .unwrap_err()
                    .starts_with("metadata.uid: Invalid value"),
                "{raw}"
            );
        }
        // A stored object without a uid (legacy / direct-seeded) gets one
        // assigned before the fence -- the server owns uid assignment.
        let mut legacy = json!({"metadata": {"name": "n"}});
        ensure_object_uid(&mut legacy);
        assert_eq!(require_final_identity(&legacy, "n"), Ok(()));
    }
}
