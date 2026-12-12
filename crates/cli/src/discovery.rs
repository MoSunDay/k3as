//! API discovery wiring (TODO **T1.1**, S7 skeleton).
//!
//! Builds the [`SchemaRegistry`] served by `init-pro server`: core/v1
//! pass-through (now including `endpoints` for the T3.1a endpoints
//! controller and `persistentvolumeclaims` for the T3.1b StatefulSet
//! controller), the `apps/v1` group (T3.1a Deployment/ReplicaSet
//! controllers, T3.1b StatefulSet + its `controllerrevisions` history and
//! the controller-driven DaemonSet — T3.1b),
//! `coordination.k8s.io/v1` (Lease — leader election, decision **Q18**), the
//! `init-pro.io/v1` group, and `argoproj.io/v1alpha1` (T7.3 Scope A:
//! Workflow + CronWorkflow, schema-only CRUD — no workflow controller yet). The actual HTTP serving is **T1.2**; this
//! module hands T1.2 a byte-correct registry today and is exercised at startup.

use api::{
    agent, api_group_list, argoproj, build, core_api_versions, initpro, llm, networking, pipeline,
    traffic, SchemaRegistry,
};

/// The served schema registry: core/v1 + apps/v1 + coordination.k8s.io/v1
/// native types + init-pro.io/v1 CRDs.
///
/// `auth_armed` (T1.3a/b, **Q47**): with `--token-file` the registry ALSO
/// carries `rbac.authorization.k8s.io/v1` (Role/ClusterRole/RoleBinding/
/// ClusterRoleBinding) and core ServiceAccount — the auth plane's storage
/// types. Without it the schema stays byte-identical to the pre-T1.3
/// surface (golden G02/G03 pin the default posture).
pub fn served_schema(auth_armed: bool) -> SchemaRegistry {
    let mut reg = SchemaRegistry::with_core_v1();
    // Endpoints is core/v1: the endpoints controller (T3.1a) reflects Service
    // selector membership into it.
    reg.register_native::<k8s_openapi::api::core::v1::Endpoints>();
    // PersistentVolumeClaim is core/v1: created by the T3.1b StatefulSet
    // controller from volumeClaimTemplates (lazy storage, decision Q22 —
    // no binder until T6.2).
    reg.register_native::<k8s_openapi::api::core::v1::PersistentVolumeClaim>();
    // apps/v1: Deployment + ReplicaSet are driven by the T3.1a controllers;
    // StatefulSet (T3.1b) records its pod-template history as
    // ControllerRevision objects; DaemonSet (T3.1b) is controller-driven
    // too (per-node one-pod-per-matching-node scheduling, golden G20),
    // registered so the group/version contract is stable.
    reg.register_native::<k8s_openapi::api::apps::v1::Deployment>();
    reg.register_native::<k8s_openapi::api::apps::v1::ReplicaSet>();
    reg.register_native::<k8s_openapi::api::apps::v1::StatefulSet>();
    reg.register_native::<k8s_openapi::api::apps::v1::ControllerRevision>();
    reg.register_native::<k8s_openapi::api::apps::v1::DaemonSet>();
    // coordination.k8s.io/v1: Lease backs controller-manager leader election
    // (decision Q18: Lease object + CAS, not etcd leases).
    reg.register_native::<k8s_openapi::api::coordination::v1::Lease>();
    // argoproj.io/v1alpha1 (T7.3 Scope A): Workflow + CronWorkflow are
    // served as first-class built-ins — full CRUD/watch/SSA via the generic
    // routes, schema-only (the workflow controller is a later scope, Q30).
    argoproj::register(&mut reg);
    initpro::register(&mut reg);
    // init-pro.io/v1 Agent (TODO **A3**, Q35): a schedulable opencoder session,
    // served through the same generic CRUD/watch routes as any CRD.
    agent::register(&mut reg);
    // init-pro.io/v1 Llm (TODO 03-1): first-class ORLM inference workload.
    llm::register(&mut reg);
    // T8.2 (Q57): TrafficSplit — weighted traffic switching for the
    // NodePort entry Service; reflected by the Router's split reflector.
    traffic::register(&mut reg);
    // T8.3 (Q56): ServicePipeline + Build — the in-process CI/CD controller
    // builds, publishes to the embedded registry, and patches the target
    // Deployment image.
    pipeline::register(&mut reg);
    build::register(&mut reg);
    // networking.k8s.io/v1 (Q32): Ingress + IngressClass feed the built-in
    // openrusty gateway (generic CRUD/watch routes; the gateway reflects
    // the same objects through its storage watchers).
    networking::register(&mut reg);
    if auth_armed {
        // T1.3b (Q47): the RBAC group rides the same generic CRUD/watch
        // routes; ServiceAccount (D7 subset) is the namespaced identity
        // face (no token controller — static tokens carry SA identity
        // as a group).
        api::rbac::register(&mut reg);
        reg.register_native::<k8s_openapi::api::core::v1::ServiceAccount>();
    }
    reg
}

/// One-line summary of served API groups (for startup logging).
pub fn served_groups_summary(reg: &SchemaRegistry, server_addr: &str) -> String {
    let core = core_api_versions(reg, server_addr);
    let groups = api_group_list(reg);
    let mut names: Vec<&str> = groups.groups.iter().map(|g| g.name.as_str()).collect();
    names.insert(0, "(core)");
    format!(
        "serving core versions [{}] + {} group(s): {}",
        core.versions.join(", "),
        groups.groups.len(),
        names.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use api::api_resource_list;
    use api::GroupVersionKind;

    #[test]
    fn served_schema_has_core_and_initpro() {
        let reg = served_schema(false);
        assert!(reg.len() >= 21); // 9 core/v1 + 5 apps/v1 + coordination + 2 argoproj + 2 networking + 1 init-pro.io + agents
        let summary = served_groups_summary(&reg, "127.0.0.1:6443");
        assert!(summary.contains("(core)"));
        assert!(summary.contains("init-pro.io"));
        assert!(summary.contains("v1"));
        // T3.1a: apps/v1 + coordination.k8s.io/v1 must be served groups.
        assert!(summary.contains("apps"));
        assert!(summary.contains("coordination.k8s.io"));
        // ... with the exact resource index the controllers depend on
        // (T3.1b: StatefulSet is live and owns ControllerRevision history).
        let apps = api_resource_list(&reg, "apps", "v1").expect("apps/v1 served");
        let names: Vec<&str> = apps.resources.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "controllerrevisions",
                "daemonsets",
                "deployments",
                "replicasets",
                "statefulsets"
            ]
        );
        let coordination =
            api_resource_list(&reg, "coordination.k8s.io", "v1").expect("coordination served");
        assert!(coordination.resources.iter().any(|r| r.name == "leases"));
        // T7.3 Scope A: argoproj.io/v1alpha1 serves Workflow + CronWorkflow
        // with their kubectl short names (wf / cwf, cronwf).
        let argo = api_resource_list(&reg, "argoproj.io", "v1alpha1").expect("argoproj served");
        let wf = argo
            .resources
            .iter()
            .find(|r| r.name == "workflows")
            .expect("workflows served");
        assert_eq!(wf.short_names, Some(vec!["wf".to_string()]));
        let cwf = argo
            .resources
            .iter()
            .find(|r| r.name == "cronworkflows")
            .expect("cronworkflows served");
        assert_eq!(
            cwf.short_names,
            Some(vec!["cwf".to_string(), "cronwf".to_string()])
        );
        // core/v1 now includes endpoints (T3.1a) and persistentvolumeclaims
        // (T3.1b StatefulSet claims, lazy storage Q22).
        // Q32: networking.k8s.io/v1 serves ingresses (short name `ing`,
        // namespaced) + ingressclasses (cluster-scoped).
        assert!(summary.contains("networking.k8s.io"));
        let net = api_resource_list(&reg, "networking.k8s.io", "v1")
            .expect("networking.k8s.io/v1 served");
        let ing = net
            .resources
            .iter()
            .find(|r| r.name == "ingresses")
            .expect("ingresses served");
        assert_eq!(ing.kind, "Ingress");
        assert_eq!(ing.short_names, Some(vec!["ing".to_string()]));
        assert!(ing.namespaced);
        let classes = net
            .resources
            .iter()
            .find(|r| r.name == "ingressclasses")
            .expect("ingressclasses served");
        assert_eq!(classes.kind, "IngressClass");
        assert!(!classes.namespaced);
        let core = api_resource_list(&reg, "", "v1").expect("core/v1 served");
        assert!(core.resources.iter().any(|r| r.name == "endpoints"));
        assert!(core
            .resources
            .iter()
            .any(|r| r.name == "persistentvolumeclaims"));
    }

    #[test]
    fn served_schema_has_agents() {
        let reg = served_schema(false);
        // TODO **A3** (Q35): `agents` rides the generic routes as-is, so the
        // GVK<->GVR join must exist with the exact kubectl-facing metadata.
        let info = reg
            .get(&GroupVersionKind::gvk("init-pro.io", "v1", "Agent"))
            .expect("Agent GVK resolved");
        assert_eq!(info.kind, "Agent");
        assert_eq!(info.resource, "agents");
        assert_eq!(info.list_kind, "AgentList");
        assert!(info.scope.is_namespaced());
        assert_eq!(info.short_names, vec!["ag".to_string()]);
        // ... and discovery projects it under the init-pro.io/v1 group.
        let group = api_resource_list(&reg, "init-pro.io", "v1").expect("init-pro.io/v1 served");
        let agents = group
            .resources
            .iter()
            .find(|r| r.name == "agents")
            .expect("agents served");
        assert_eq!(agents.kind, "Agent");
        assert_eq!(agents.short_names, Some(vec!["ag".to_string()]));
        assert!(agents.namespaced);
    }

    #[test]
    fn auth_armed_schema_adds_rbac_and_serviceaccount_only() {
        // T1.3a/b (Q47): --token-file adds rbac.authorization.k8s.io/v1
        // (4 kinds) + core ServiceAccount; the default (no-auth) schema
        // must stay byte-identical (golden G02/G03).
        let plain = served_schema(false);
        let armed = served_schema(true);
        assert!(armed.len() > plain.len(), "armed schema is strictly larger");
        let diff = armed.len() - plain.len();
        assert_eq!(diff, 5, "4 rbac kinds + serviceaccounts");

        let core = api_resource_list(&armed, "", "v1").expect("core/v1");
        assert!(
            core.resources.iter().any(|r| r.name == "serviceaccounts"),
            "ServiceAccount rides core/v1 when armed"
        );
        let plain_core = api_resource_list(&plain, "", "v1").expect("core/v1");
        assert!(
            !plain_core
                .resources
                .iter()
                .any(|r| r.name == "serviceaccounts"),
            "no ServiceAccount in the default posture"
        );

        let rbac = api_resource_list(&armed, "rbac.authorization.k8s.io", "v1")
            .expect("rbac group served when armed");
        let names: Vec<&str> = rbac.resources.iter().map(|r| r.name.as_str()).collect();
        for want in [
            "roles",
            "clusterroles",
            "rolebindings",
            "clusterrolebindings",
        ] {
            assert!(names.contains(&want), "rbac {want} served");
        }
        assert!(
            api_resource_list(&plain, "rbac.authorization.k8s.io", "v1").is_none(),
            "no rbac group in the default posture"
        );
    }

    #[test]
    fn served_schema_has_llms() {
        let reg = served_schema(false);
        let info = reg
            .get(&GroupVersionKind::gvk("init-pro.io", "v1", "Llm"))
            .expect("Llm GVK resolved");
        assert_eq!(info.kind, "Llm");
        assert_eq!(info.resource, "llms");
        assert_eq!(info.list_kind, "LlmList");
        assert!(info.scope.is_namespaced());
        assert_eq!(info.short_names, vec!["llm".to_string()]);
        let group = api_resource_list(&reg, "init-pro.io", "v1").expect("init-pro.io/v1 served");
        let llms = group
            .resources
            .iter()
            .find(|r| r.name == "llms")
            .expect("llms served");
        assert_eq!(llms.kind, "Llm");
        assert_eq!(llms.short_names, Some(vec!["llm".to_string()]));
        assert!(llms.namespaced);
        let golden: serde_json::Value =
            serde_json::from_str(include_str!("../../../golden/discovery-initpro-v1.json"))
                .expect("golden discovery-initpro-v1.json parses");
        let actual = serde_json::to_value(&group).expect("serialize APIResourceList");
        assert_eq!(
            actual, golden,
            "G04 discovery-initpro-v1.json fixture parity"
        );
    }
}
