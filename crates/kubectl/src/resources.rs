//! Complete Kubernetes + `init-pro.io/v1` + `argoproj.io/v1alpha1` resource
//! catalog and REST path builder for `kubectl get|apply|delete|describe`.
#![forbid(unsafe_code)]

pub(crate) const CORE_API_VERSION: &str = "v1";
pub(crate) const APPS_API_VERSION: &str = "apps/v1";
pub(crate) const NETWORKING_API_VERSION: &str = "networking.k8s.io/v1";
pub(crate) const RBAC_API_VERSION: &str = "rbac.authorization.k8s.io/v1";
pub(crate) const INITPRO_API_VERSION: &str = "init-pro.io/v1";
pub(crate) const ARGO_API_VERSION: &str = "argoproj.io/v1alpha1";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ResourceSpec {
    pub api_version: &'static str,
    pub plural: &'static str,
    pub namespaced: bool,
}

impl ResourceSpec {
    const fn namespaced(api_version: &'static str, plural: &'static str) -> Self {
        Self {
            api_version,
            plural,
            namespaced: true,
        }
    }

    const fn cluster(api_version: &'static str, plural: &'static str) -> Self {
        Self {
            api_version,
            plural,
            namespaced: false,
        }
    }
}

/// Resolve any supported kind, plural, or short alias (case-insensitive) to
/// its canonical `(apiVersion, plural, namespaced)` REST spec.
pub(crate) fn resolve_resource(kind: &str) -> Result<ResourceSpec, String> {
    match kind.to_ascii_lowercase().as_str() {
        // Core v1 (namespaced)
        "pod" | "pods" | "po" => Ok(ResourceSpec::namespaced(CORE_API_VERSION, "pods")),
        "service" | "services" | "svc" => Ok(ResourceSpec::namespaced(CORE_API_VERSION, "services")),
        "endpoint" | "endpoints" | "ep" => {
            Ok(ResourceSpec::namespaced(CORE_API_VERSION, "endpoints"))
        }
        "configmap" | "configmaps" | "cm" => {
            Ok(ResourceSpec::namespaced(CORE_API_VERSION, "configmaps"))
        }
        "secret" | "secrets" => Ok(ResourceSpec::namespaced(CORE_API_VERSION, "secrets")),
        "serviceaccount" | "serviceaccounts" | "sa" => {
            Ok(ResourceSpec::namespaced(CORE_API_VERSION, "serviceaccounts"))
        }
        "event" | "events" | "ev" => Ok(ResourceSpec::namespaced(CORE_API_VERSION, "events")),
        // Core v1 (cluster-scoped)
        "node" | "nodes" | "no" => Ok(ResourceSpec::cluster(CORE_API_VERSION, "nodes")),
        "namespace" | "namespaces" | "ns" => {
            Ok(ResourceSpec::cluster(CORE_API_VERSION, "namespaces"))
        }
        // apps/v1
        "deployment" | "deployments" | "deploy" => {
            Ok(ResourceSpec::namespaced(APPS_API_VERSION, "deployments"))
        }
        "replicaset" | "replicasets" | "rs" => {
            Ok(ResourceSpec::namespaced(APPS_API_VERSION, "replicasets"))
        }
        "daemonset" | "daemonsets" | "ds" => {
            Ok(ResourceSpec::namespaced(APPS_API_VERSION, "daemonsets"))
        }
        "statefulset" | "statefulsets" | "sts" => {
            Ok(ResourceSpec::namespaced(APPS_API_VERSION, "statefulsets"))
        }
        // networking.k8s.io/v1
        "ingress" | "ingresses" | "ing" => {
            Ok(ResourceSpec::namespaced(NETWORKING_API_VERSION, "ingresses"))
        }
        "ingressclass" | "ingressclasses" => Ok(ResourceSpec::cluster(
            NETWORKING_API_VERSION,
            "ingressclasses",
        )),
        "networkpolicy" | "networkpolicies" | "netpol" => Ok(ResourceSpec::namespaced(
            NETWORKING_API_VERSION,
            "networkpolicies",
        )),
        // rbac.authorization.k8s.io/v1
        "role" | "roles" => Ok(ResourceSpec::namespaced(RBAC_API_VERSION, "roles")),
        "rolebinding" | "rolebindings" => {
            Ok(ResourceSpec::namespaced(RBAC_API_VERSION, "rolebindings"))
        }
        "clusterrole" | "clusterroles" => {
            Ok(ResourceSpec::cluster(RBAC_API_VERSION, "clusterroles"))
        }
        "clusterrolebinding" | "clusterrolebindings" => Ok(ResourceSpec::cluster(
            RBAC_API_VERSION,
            "clusterrolebindings",
        )),
        // init-pro.io/v1
        "agent" | "agents" | "ag" => Ok(ResourceSpec::namespaced(INITPRO_API_VERSION, "agents")),
        "llm" | "llms" => Ok(ResourceSpec::namespaced(INITPRO_API_VERSION, "llms")),
        "trafficsplit" | "trafficsplits" | "ts" => {
            Ok(ResourceSpec::namespaced(INITPRO_API_VERSION, "trafficsplits"))
        }
        "servicepipeline" | "servicepipelines" | "sp" => Ok(ResourceSpec::namespaced(
            INITPRO_API_VERSION,
            "servicepipelines",
        )),
        "build" | "builds" | "bld" => Ok(ResourceSpec::namespaced(INITPRO_API_VERSION, "builds")),
        // argoproj.io/v1alpha1
        "workflow" | "workflows" | "wf" => {
            Ok(ResourceSpec::namespaced(ARGO_API_VERSION, "workflows"))
        }
        "cronworkflow" | "cronworkflows" | "cwf" | "cronwf" => {
            Ok(ResourceSpec::namespaced(ARGO_API_VERSION, "cronworkflows"))
        }
        other => Err(format!(
            "unsupported resource kind {other:?}: core v1 supports pods/po, nodes/no, namespaces/ns, \
             services/svc, endpoints/ep, configmaps/cm, secrets, serviceaccounts/sa, events/ev; \
             apps/v1 supports deployments/deploy, replicasets/rs, daemonsets/ds, statefulsets/sts; \
             networking.k8s.io/v1 supports ingresses/ing, networkpolicies/netpol; \
             rbac.authorization.k8s.io/v1 supports roles, rolebindings, clusterroles, clusterrolebindings; \
             argoproj.io/v1alpha1 supports workflow (workflows, wf) and cronworkflow (cronworkflows, cwf, cronwf); \
             init-pro.io/v1 supports agent (agents, ag), llm (llms), trafficsplits (ts), \
             servicepipelines (sp) and builds (bld)"
        )),
    }
}

/// True when `plural` is a known cluster-scoped resource.
pub(crate) fn is_cluster_scoped_plural(plural: &str) -> bool {
    matches!(
        plural,
        "nodes" | "namespaces" | "ingressclasses" | "clusterroles" | "clusterrolebindings"
    )
}

/// Build the apiserver REST path for a resource spec, optional namespace
/// (`None` on a namespaced resource means `--all-namespaces` list), optional
/// item name, and optional `labelSelector`.
pub(crate) fn build_resource_path(
    spec: ResourceSpec,
    ns: Option<&str>,
    name: Option<&str>,
    label_selector: Option<&str>,
) -> String {
    let prefix = if spec.api_version == CORE_API_VERSION {
        "/api/v1".to_string()
    } else {
        format!("/apis/{}", spec.api_version)
    };
    let mut path = if spec.namespaced {
        match (ns, name) {
            (Some(n), Some(item)) => format!("{prefix}/namespaces/{n}/{}/{item}", spec.plural),
            (Some(n), None) => format!("{prefix}/namespaces/{n}/{}", spec.plural),
            (None, Some(item)) => format!("{prefix}/namespaces/default/{}/{item}", spec.plural),
            (None, None) => format!("{prefix}/{}", spec.plural),
        }
    } else {
        match name {
            Some(item) => format!("{prefix}/{}/{item}", spec.plural),
            None => format!("{prefix}/{}", spec.plural),
        }
    };
    if let Some(sel) = label_selector.filter(|s| !s.trim().is_empty()) {
        path.push_str("?labelSelector=");
        path.push_str(&percent_encode_query(sel));
    }
    path
}

/// Percent-encode a query parameter value (RFC 3986 unreserved bytes untouched).
pub(crate) fn percent_encode_query(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for &b in raw.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_core_apps_networking_rbac_and_custom_resources() {
        assert_eq!(
            resolve_resource("po").unwrap(),
            ResourceSpec::namespaced("v1", "pods")
        );
        assert_eq!(
            resolve_resource("nodes").unwrap(),
            ResourceSpec::cluster("v1", "nodes")
        );
        assert_eq!(
            resolve_resource("ns").unwrap(),
            ResourceSpec::cluster("v1", "namespaces")
        );
        assert_eq!(
            resolve_resource("deploy").unwrap(),
            ResourceSpec::namespaced("apps/v1", "deployments")
        );
        assert_eq!(
            resolve_resource("svc").unwrap(),
            ResourceSpec::namespaced("v1", "services")
        );
        assert_eq!(
            resolve_resource("ing").unwrap(),
            ResourceSpec::namespaced("networking.k8s.io/v1", "ingresses")
        );
        assert_eq!(
            resolve_resource("clusterrole").unwrap(),
            ResourceSpec::cluster("rbac.authorization.k8s.io/v1", "clusterroles")
        );
        assert_eq!(
            resolve_resource("cm").unwrap(),
            ResourceSpec::namespaced("v1", "configmaps")
        );
    }

    #[test]
    fn builds_core_cluster_and_all_namespaces_paths() {
        let pod = resolve_resource("pods").unwrap();
        assert_eq!(
            build_resource_path(pod, Some("default"), None, None),
            "/api/v1/namespaces/default/pods"
        );
        assert_eq!(
            build_resource_path(pod, Some("prod"), Some("web-1"), None),
            "/api/v1/namespaces/prod/pods/web-1"
        );
        assert_eq!(
            build_resource_path(pod, None, None, Some("app=web,tier!=db")),
            "/api/v1/pods?labelSelector=app%3Dweb%2Ctier%21%3Ddb"
        );
        let node = resolve_resource("nodes").unwrap();
        assert_eq!(
            build_resource_path(node, Some("ignored"), None, None),
            "/api/v1/nodes"
        );
        assert_eq!(
            build_resource_path(node, Some("ignored"), Some("n1"), None),
            "/api/v1/nodes/n1"
        );
    }
}
