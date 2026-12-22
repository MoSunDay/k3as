//! Strongly-consistent, inverted-index RBAC authorization cache (TODO 03-3).
//!
//! Compiles `ClusterRole`, `Role`, `ClusterRoleBinding`, and `RoleBinding`
//! objects into O(1) user/group -> `Vec<PolicyRule>` lookup maps keyed by
//! `store.group_revision("rbac.authorization.k8s.io")`.
//!
//! Consistency guarantees:
//! - Any RBAC create/update/delete (via HTTP or direct storage write) bumps
//!   the `rbac.authorization.k8s.io` group revision immediately, so revoked
//!   permissions take effect on the very next request (zero stale allow window).
//! - Unrelated writes (Pods, Leases, Events, ConfigMaps, Workflows) do NOT
//!   bump the RBAC group revision, keeping the cache hot under heavy cluster churn.
//! - Cache hits perform zero heap allocations and zero storage scans.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use api::rbac::{ClusterRole, ClusterRoleBinding, PolicyRule, Role, RoleBinding, Subject};
use storage::{KeyPrefix, Revision, StorageBackend};

use crate::authn::Identity;
use crate::authz::{rules_grant, Attrs, RBAC_GROUP};

type SubjectRules = HashMap<String, Vec<PolicyRule>>;
type NamespacedSubjectRules = HashMap<String, SubjectRules>;

struct RbacIndex {
    built_rev: Revision,
    cluster_by_user: SubjectRules,
    cluster_by_group: SubjectRules,
    ns_by_user: NamespacedSubjectRules,
    ns_by_group: NamespacedSubjectRules,
}

impl RbacIndex {
    fn allows(&self, identity: &Identity, attrs: &Attrs) -> bool {
        if let Some(rules) = self.cluster_by_user.get(identity.user.as_str()) {
            if rules_grant(rules, attrs) {
                return true;
            }
        }
        for group in &identity.groups {
            if let Some(rules) = self.cluster_by_group.get(group.as_str()) {
                if rules_grant(rules, attrs) {
                    return true;
                }
            }
        }
        let Some(req_ns) = attrs.namespace.as_deref() else {
            return false;
        };
        if let Some(rules) = self
            .ns_by_user
            .get(req_ns)
            .and_then(|m| m.get(identity.user.as_str()))
        {
            if rules_grant(rules, attrs) {
                return true;
            }
        }
        if let Some(group_map) = self.ns_by_group.get(req_ns) {
            for group in &identity.groups {
                if let Some(rules) = group_map.get(group.as_str()) {
                    if rules_grant(rules, attrs) {
                        return true;
                    }
                }
            }
        }
        false
    }
}

/// Shared RBAC cache attached to [`crate::state::AppState`].
pub(crate) struct RbacCache {
    index: RwLock<Option<Arc<RbacIndex>>>,
    rebuilds: AtomicU64,
}

impl RbacCache {
    pub(crate) fn new_shared() -> Arc<Self> {
        Arc::new(Self {
            index: RwLock::new(None),
            rebuilds: AtomicU64::new(0),
        })
    }

    #[cfg(test)]
    pub(crate) fn rebuild_count(&self) -> u64 {
        self.rebuilds.load(Ordering::Relaxed)
    }

    pub(crate) async fn authorize(
        &self,
        store: &Arc<dyn StorageBackend>,
        identity: &Identity,
        attrs: &Attrs,
    ) -> bool {
        let rbac_rev = store.group_revision(RBAC_GROUP).await.unwrap_or(0);
        let cached = {
            let g = self.index.read().unwrap_or_else(|e| e.into_inner());
            g.as_ref()
                .filter(|idx| idx.built_rev == rbac_rev)
                .map(Arc::clone)
        };
        let idx = match cached {
            Some(idx) => idx,
            None => self.rebuild(store).await,
        };
        idx.allows(identity, attrs)
    }

    async fn rebuild(&self, store: &Arc<dyn StorageBackend>) -> Arc<RbacIndex> {
        let rev_before = store.group_revision(RBAC_GROUP).await.unwrap_or(0);
        let cluster_roles = load_cluster_roles(store).await;
        let roles = load_roles(store).await;
        let crbs: Vec<ClusterRoleBinding> = load_shared(store, "clusterrolebindings").await;
        let rbs: Vec<RoleBinding> = load_shared(store, "rolebindings").await;
        let rev_after = store.group_revision(RBAC_GROUP).await.unwrap_or(0);

        let mut cluster_by_user: SubjectRules = HashMap::new();
        let mut cluster_by_group: SubjectRules = HashMap::new();
        for crb in &crbs {
            if crb.role_ref.kind != "ClusterRole" {
                continue;
            }
            let Some(rules) = cluster_roles.get(&crb.role_ref.name) else {
                continue;
            };
            insert_subjects(
                &crb.subjects,
                rules,
                &mut cluster_by_user,
                &mut cluster_by_group,
            );
        }

        let mut ns_by_user: NamespacedSubjectRules = HashMap::new();
        let mut ns_by_group: NamespacedSubjectRules = HashMap::new();
        for rb in &rbs {
            let ns = rb.metadata.namespace.as_deref().unwrap_or_default();
            let rules = match rb.role_ref.kind.as_str() {
                "Role" => roles.get(&(ns.to_string(), rb.role_ref.name.clone())),
                "ClusterRole" => cluster_roles.get(&rb.role_ref.name),
                _ => None,
            };
            let Some(rules) = rules else {
                continue;
            };
            let u_map = ns_by_user.entry(ns.to_string()).or_default();
            let g_map = ns_by_group.entry(ns.to_string()).or_default();
            insert_subjects(&rb.subjects, rules, u_map, g_map);
        }

        let idx = Arc::new(RbacIndex {
            built_rev: rev_after,
            cluster_by_user,
            cluster_by_group,
            ns_by_user,
            ns_by_group,
        });
        self.rebuilds.fetch_add(1, Ordering::Relaxed);
        // Only publish to the shared cache if no concurrent RBAC mutation raced
        // our reads; otherwise return the fresh evaluation without caching a torn view.
        if rev_before == rev_after {
            let mut g = self.index.write().unwrap_or_else(|e| e.into_inner());
            if g.as_ref().is_none_or(|cur| cur.built_rev <= rev_after) {
                *g = Some(Arc::clone(&idx));
            }
        }
        idx
    }
}

fn insert_subjects(
    subjects: &[Subject],
    rules: &[PolicyRule],
    by_user: &mut SubjectRules,
    by_group: &mut SubjectRules,
) {
    for subj in subjects {
        match subj.kind.as_str() {
            "User" => by_user
                .entry(subj.name.clone())
                .or_default()
                .extend(rules.iter().cloned()),
            "Group" => by_group
                .entry(subj.name.clone())
                .or_default()
                .extend(rules.iter().cloned()),
            "ServiceAccount" => {
                let sa = format!("system:serviceaccount:{}:{}", subj.namespace, subj.name);
                by_group
                    .entry(sa)
                    .or_default()
                    .extend(rules.iter().cloned());
            }
            _ => {}
        }
    }
}

async fn load_shared<T: serde::de::DeserializeOwned>(
    store: &Arc<dyn StorageBackend>,
    resource: &str,
) -> Vec<T> {
    store
        .list_shared_with_revision(&KeyPrefix::new(RBAC_GROUP, resource, None))
        .await
        .map(|(entries, _)| entries)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|e| serde_json::from_value(e.value.clone()).ok())
        .collect()
}

async fn load_cluster_roles(store: &Arc<dyn StorageBackend>) -> HashMap<String, Vec<PolicyRule>> {
    let crs: Vec<ClusterRole> = load_shared(store, "clusterroles").await;
    crs.into_iter()
        .filter_map(|cr| cr.metadata.name.map(|n| (n, cr.rules)))
        .collect()
}

async fn load_roles(store: &Arc<dyn StorageBackend>) -> HashMap<(String, String), Vec<PolicyRule>> {
    let roles: Vec<Role> = load_shared(store, "roles").await;
    roles
        .into_iter()
        .filter_map(|r| {
            let ns = r.metadata.namespace.unwrap_or_default();
            r.metadata.name.map(|n| ((ns, n), r.rules))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use storage::{EmbeddedStorage, Key};

    fn get_cm_attrs(ns: &str) -> Attrs {
        Attrs {
            verb: "get".into(),
            group: String::new(),
            resource: "configmaps".into(),
            subresource: None,
            namespace: Some(ns.into()),
            name: Some("cm1".into()),
        }
    }

    #[tokio::test]
    async fn rbac_cache_grants_revokes_immediately_and_ignores_unrelated_writes() {
        let store: Arc<dyn StorageBackend> = Arc::new(EmbeddedStorage::new());
        let cache = RbacCache::new_shared();
        let alice = Identity {
            user: "alice".into(),
            uid: "u1".into(),
            groups: vec!["devs".into(), "system:serviceaccount:default:bot".into()],
        };
        let attrs = get_cm_attrs("default");

        // Initially denied.
        assert!(!cache.authorize(&store, &alice, &attrs).await);
        assert_eq!(cache.rebuild_count(), 1);

        // Unrelated Pod writes must NOT invalidate RBAC cache.
        for i in 0..20 {
            store
                .create(
                    &Key::new("", "pods", "default", format!("p-{i}")),
                    json!({}),
                )
                .await
                .unwrap();
        }
        assert!(!cache.authorize(&store, &alice, &attrs).await);
        assert_eq!(
            cache.rebuild_count(),
            1,
            "pod writes must not bust RBAC cache"
        );

        // Grant Role + RoleBinding for ServiceAccount -> immediate allow.
        store
            .create(
                &Key::new(RBAC_GROUP, "roles", "default", "cm-reader"),
                json!({
                    "apiVersion": "rbac.authorization.k8s.io/v1", "kind": "Role",
                    "metadata": {"name": "cm-reader", "namespace": "default"},
                    "rules": [{"apiGroups": [""], "resources": ["configmaps"], "verbs": ["get"]}]
                }),
            )
            .await
            .unwrap();
        let rb_key = Key::new(RBAC_GROUP, "rolebindings", "default", "bind-bot");
        store
            .create(
                &rb_key,
                json!({
                    "apiVersion": "rbac.authorization.k8s.io/v1", "kind": "RoleBinding",
                    "metadata": {"name": "bind-bot", "namespace": "default"},
                    "subjects": [{"kind": "ServiceAccount", "name": "bot", "namespace": "default"}],
                    "roleRef": {"apiGroup": RBAC_GROUP, "kind": "Role", "name": "cm-reader"}
                }),
            )
            .await
            .unwrap();

        assert!(cache.authorize(&store, &alice, &attrs).await);
        assert!(
            !cache
                .authorize(&store, &alice, &get_cm_attrs("other-ns"))
                .await
        );
        let after_grant = cache.rebuild_count();
        assert!(cache.authorize(&store, &alice, &attrs).await);
        assert_eq!(
            cache.rebuild_count(),
            after_grant,
            "hot hit must not rebuild"
        );

        // Revoke RoleBinding -> immediate deny on next request (zero stale window).
        store.delete(&rb_key, None).await.unwrap();
        assert!(!cache.authorize(&store, &alice, &attrs).await);
    }
}
