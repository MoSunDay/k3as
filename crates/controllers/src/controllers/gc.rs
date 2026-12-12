//! Garbage collector (TODO **T3.1b**, decision **Q20**).
//!
//! Two entry points:
//!  - [`sweep`]: list every dependent kind cluster-wide; when an object's
//!    **controller** ownerReference names a *managed* owner kind that no
//!    longer exists (informer cache lookup), delete the dependent. Unknown
//!    owner kinds are skipped (upstream GC only acts on owners it can
//!    verify). The delete is a compare-and-delete against the revision
//!    THIS pass listed ([`Client::delete_if_revision`], Q20): a Conflict
//!    (the dependent changed since the LIST -- e.g. the orphan pass already
//!    stripped its ownerReference) and NotFound are benign skips left for
//!    the next pass, a listed object without a `resourceVersion` is kept
//!    (fail closed), and the sweep NEVER falls back to a blind delete.
//!  - [`handle_owner_deleted`]: fired from the owner informers' DELETE
//!    events (post-apply). Default (`Background`, Q20) = immediate cascade
//!    via `sweep`; when the deleted object carries `metadata.annotations[
//!    "init-pro.io/deletion-propagation"] = "Orphan"` (stamped by the
//!    apiserver's `?propagationPolicy=Orphan` DELETE) the dependents keep
//!    living: their matching controller ownerReference is stripped. It runs
//!    as a task of the leadership-owned set (`gc_orphan::run_task_supervisor`
//!    + `gc_tasks`), never detached, so leadership loss aborts it.
//!
//! Cadence: event-driven (owner DELETE) plus a 2s periodic backstop sweep in
//! the runner. Orphan-vs-backstop ordering (Q20): the patch pass cannot run
//! synchronously in the event handler, so the orphan intent is registered
//! first and [`sweep`] skips the dependents of a pending intent until the
//! patch pass completes (`gc_orphan`, including its retry/backoff and
//! stale-intent pruning). Registration is two-phase so the intent exists
//! BEFORE the owner leaves the cache: the informer's synchronous PRE-apply
//! hook ([`register_orphan_delete`], pending) runs ahead of
//! `ObjectStore::apply_event`, and the post-apply handler
//! ([`handle_owner_deleted`], applied) activates it and hands off / spawns.
//! Until activation a pending intent is exempt from `prune_stale` -- the
//! owner is still cached at that point and would otherwise read as "live".
//!
//! Static-review hardening (T3.1b, Q20), each pinned by regression tests:
//! (1) the destructive decision is ONE atomic step,
//! [`OrphanIntents::authorize_deletion`], taken after the owner was observed
//! absent (a pre-apply registration precedes the cache removal, so it is
//! visible there) and recorded as a claim a later registration revokes --
//! a revoked claim fails the pass, so no prune follows a raced delete;
//! (2) both prunes are scoped to the token taken before the pass judged
//! anything, so an intent registered / handed to a worker later survives;
//! (3) `prune_stale` is uid-strict: a same-named successor never retires
//! its predecessor's intent; (4) the orphan pass patches only against the
//! listed revision and keeps an unguardable object; (5) every GC task runs
//! in the leadership-owned `JoinSet` -- no detached spawn outlives a term.
//! Boundary (acknowledged, unchanged): a deletion a relist discovers
//! (synthetic DELETE, `prev: None`) carries no owner object, so no intent
//! can be registered for it; and the registry is process-local memory with
//! no crash safety (see `gc_orphan`).
//! V1 race note (Q20, accepted): a just-created owner may be briefly absent
//! from an informer cache, so a sweep can delete -- and its controller then
//! recreate -- a dependent; the system self-heals and no durable state
//! diverges. Fine-grained solid/weak owner graphs, uid-based tombstones and
//! foreground (blocking) deletion are not modeled in v1 (which is also why
//! the orphan intent is process-local, not crash-durable -- see
//! `gc_orphan`).
//!
//! A3 (P2 hardening): `persistentvolumeclaims` is NOT in the sweep universe.
//! StatefulSet claims carry a controller ownerRef for ownership
//! bookkeeping, but upstream keeps them across STS deletion
//! (`persistentVolumeClaimRetentionPolicy` defaults to Retain) -- sweeping
//! them was silent data loss.
//!
//! A2 (per-owner-kind authority): a dependent is reaped ONLY when the
//! cache serving its owner kind is authoritative
//! ([`Caches::is_authoritative`]), i.e. a reflector LISTed that owner
//! universe. An unsynced view means "unknown", never "absent". This is
//! what makes `--disable-pipeline` safe (T8.3, Q56): the plane off leaves
//! `servicepipelines` detached (empty + unsynced), so existing Build /
//! canary Deployment / canary Service children of a live pipeline are
//! skipped instead of mass-deleted -- and because the test is per kind,
//! every OTHER owner kind keeps collecting its own orphans on the same
//! pass. A mounted `ObjectStore` is fail-closed by construction: it starts
//! UNSYNCED (`ObjectStore::new`), so a cache nobody LISTed into can never
//! authorize a delete; the informer marks it unsynced again before every
//! re-list backoff (`informer::relist_backoff`), closing the disconnected
//! window for cold starts, leader moves and watch lag alike.
//!
//! JSON-only wire (Q10); pure functions + storage-side effects, no classes.

use std::collections::HashSet;
use std::sync::Arc;

use serde_json::Value;
use storage::{Key, KeyPrefix};

use crate::client::Client;
use crate::controllers::gc_claims::{ClaimOutcome, DeleteVerdict, DependentKey};
use crate::controllers::gc_orphan::{self, OrphanIntents, OwnerIdentity};
use crate::controllers::Caches;
use crate::error::ControllerError;
use crate::object::{controller_of, name, namespace, resource_version};

/// Annotation the apiserver stamps on Orphan-propagation deletes (Q20);
/// the emitted DELETE event carries it and the GC branches on it here.
pub(crate) const ORPHAN_ANNOTATION: &str = "init-pro.io/deletion-propagation";

/// `(group, resource)` of every kind the GC sweeps for dangling controller
/// ownerReferences (cluster-wide list). A5: `init-pro.io/agents` (Workflow
/// step Agent children) join the sweep universe (Q35); T8.3/Q56 adds
/// `init-pro.io/builds` (ServicePipeline children); T8.5/Q58 adds the canary
/// `apps/deployments` + core `services` children a pipeline owns.
pub(crate) const DEPENDENT_KINDS: [(&str, &str); 10] = [
    ("", "pods"),
    ("apps", "replicasets"),
    ("", "endpoints"),
    // A3: `persistentvolumeclaims` is deliberately NOT swept. StatefulSet
    // PVCs carry a controller ownerRef for ownership bookkeeping, but
    // upstream keeps them alive across STS deletion
    // (`persistentVolumeClaimRetentionPolicy` defaults to Retain).
    ("apps", "controllerrevisions"),
    ("argoproj.io", "workflows"),
    ("init-pro.io", "agents"),
    ("init-pro.io", "llms"),
    ("init-pro.io", "builds"),
    ("apps", "deployments"),
    ("", "services"),
];

/// Owner kinds the GC is authoritative over (each has an informer cache);
/// any other owner kind on a dependent is left alone.
pub(crate) const MANAGED_OWNER_KINDS: [&str; 8] = [
    "Deployment",
    "ReplicaSet",
    "Service",
    "StatefulSet",
    "DaemonSet",
    "Workflow",
    "CronWorkflow",
    "ServicePipeline",
];

/// One sweep pass: delete dependents whose managed controller owner is gone.
///
/// A2 guard, per owner kind: a dependent is deleted only when
/// [`Caches::is_authoritative`] holds for its owner kind -- a reflector
/// must have LISTed that owner universe, otherwise "absent from the cache"
/// merely means "not listed yet" (cold start, leader move) or "this plane
/// is off" (`--disable-pipeline`, T8.3/Q56). Gating per kind is the point:
/// one non-authoritative owner view holds back only its own dependents, so
/// a disabled pipeline plane can neither mass-delete Build/canary children
/// nor block collection for every other owner kind.
///
/// The only set-wide short-circuit left is the cheap "nothing is
/// authoritative yet" fast path (all reflectors still cold), which avoids
/// nine storage LISTs that could only skip. Both entry points (the
/// owner-DELETE hook and the 2s backstop) land here.
pub async fn sweep(client: &Arc<dyn Client>, caches: &Arc<Caches>) -> Result<(), ControllerError> {
    if !MANAGED_OWNER_KINDS
        .iter()
        .any(|kind| caches.is_authoritative(kind))
    {
        tracing::debug!("gc: no authoritative owner view yet; skipping sweep");
        return Ok(());
    }
    let intents: &OrphanIntents = &caches.orphan_intents;
    // Issue 2: the pass token is taken BEFORE anything is judged; both
    // prunes below are scoped to it, so an intent registered (or handed to
    // a worker) after this instant belongs to a newer generation and
    // survives this pass however it was judged.
    let pass = intents.begin_pass();
    // Stale intents must not outlive their owner: a live owner with the SAME
    // uid re-observed in an authoritative cache (replayed DELETE) drops the
    // intent here. A same-named SUCCESSOR never does (issue 3): its
    // existence says nothing about the predecessor's children, which stay
    // protected until the orphan pass strips them. An intent no dependent
    // references anymore is pruned after a complete pass below.
    intents.prune_stale(pass, caches);
    // Identities that still protect at least one dependent on THIS pass.
    let mut matched: HashSet<OwnerIdentity> = HashSet::new();
    // Per-dependent isolation (Q20): one dependent's storage error never
    // stops the pass from judging the others; the first error is reported
    // at the end, and only an error-free (COMPLETE) pass may prune.
    let mut first_err: Option<ControllerError> = None;
    for (group, resource) in DEPENDENT_KINDS {
        // Same isolation PER KIND: a LIST failure skips THIS kind (nothing
        // judged, nothing pruned) and fails the pass, but every other kind
        // is still judged. A `?` here used to abort the whole sweep.
        let listed = match client.list(&KeyPrefix::new(group, resource, None)).await {
            Ok(listed) => listed,
            Err(e) => {
                tracing::debug!(
                    group, resource, error = %e,
                    "gc: dependent LIST failed; kind skipped, the pass continues"
                );
                first_err.get_or_insert(e);
                continue;
            }
        };
        for obj in listed {
            let Some(owner) = controller_of(&obj) else {
                continue; // not controlled: not GC-owned
            };
            let (Some(owner_kind), Some(owner_name)) = (
                owner.get("kind").and_then(Value::as_str),
                owner.get("name").and_then(Value::as_str),
            ) else {
                continue;
            };
            let owner_uid = owner.get("uid").and_then(Value::as_str).unwrap_or("");
            if !MANAGED_OWNER_KINDS.contains(&owner_kind) {
                continue; // unknown owner kind: skip (upstream parity)
            }
            let ns = namespace(&obj).unwrap_or("default");
            let Some(obj_name) = name(&obj) else { continue };
            // Orphan-vs-backstop ordering (Q20): a pending Orphan deletion
            // owns these dependents until patched. Unconditional (no cache
            // authority involved) and uid-strict. Cheap early test; the
            // binding one is the atomic `authorize_deletion` below (issue 1).
            if let Some(identity) = intents.pending_for(owner_kind, ns, owner_name, owner_uid) {
                matched.insert(identity);
                tracing::trace!(
                    dependent = %format!("{group}/{resource}/{ns}/{obj_name}"),
                    owner_kind,
                    "gc: orphan intent pending; keeping dependent"
                );
                continue;
            }
            // A2/T8.3: reap only on an authoritative view of THIS owner
            // kind. `--disable-pipeline` leaves `servicepipelines`
            // detached, so Build/canary children of live pipelines are
            // skipped here while the rest of the pass keeps collecting.
            if !caches.is_authoritative(owner_kind) {
                tracing::trace!(
                    dependent = %format!("{group}/{resource}/{ns}/{obj_name}"),
                    owner_kind,
                    "gc: owner view not authoritative; keeping dependent"
                );
                continue;
            }
            // A4: the cached owner must be the SAME object, not merely a
            // same-named successor -- a deleted-then-recreated owner leaves
            // its predecessor's dependents dangling.
            if owner_in_cache(caches, owner_kind, ns, owner_name, owner_uid) {
                continue;
            }
            // Stale-LIST guard: compare-and-delete against the revision THIS
            // pass listed (the orphan pass or a reconciler may have rewritten
            // the dependent meanwhile -- Conflict, left for the next pass). A
            // listed object without a resourceVersion cannot be CAS-guarded
            // at all: fail CLOSED (keep it), never a blind delete.
            let key = Key::new(group, resource, ns, obj_name);
            let Some(rv) = resource_version(&obj) else {
                tracing::warn!(
                    dependent = %key.as_path(), owner_kind, owner_name,
                    "gc: listed dependent has no resourceVersion; keeping it (fail closed)"
                );
                continue;
            };
            // Issue 1: the ONE atomic destructive decision, taken AFTER the
            // owner was observed absent. The pre-apply hook registers the
            // Orphan intent BEFORE `apply_event` removes the owner, so a
            // registration that landed after the early `pending_for` test is
            // visible here (boundary: an owner that never entered the
            // authoritative cache). Authorized => a delete claim a later
            // registration revokes; the post-CAS check then fails the pass.
            let owner_identity = OwnerIdentity {
                kind: owner_kind.to_string(),
                namespace: ns.to_string(),
                name: owner_name.to_string(),
                uid: owner_uid.to_string(),
            };
            let dependent = DependentKey::new(group, resource, ns, obj_name);
            let claim = match intents.authorize_deletion(&owner_identity, dependent) {
                DeleteVerdict::Protected(identity) => {
                    matched.insert(identity);
                    tracing::trace!(
                        dependent = %key.as_path(), owner_kind, owner_name,
                        "gc: orphan intent/apply owns the dependent; keeping it"
                    );
                    continue;
                }
                DeleteVerdict::Authorized(claim) => claim,
            };
            let result = client.delete_if_revision(&key, rv).await;
            if intents.finish_claim(&claim) == ClaimOutcome::Revoked {
                // Detected, not prevented (process-local table, `gc_claims`):
                // fail the pass so no prune follows and the intent keeps its
                // other children.
                tracing::error!(
                    dependent = %key.as_path(), owner_kind, owner_name,
                    "gc: orphan intent registered while the dependent was being deleted"
                );
                first_err.get_or_insert(ControllerError::Conflict(format!(
                    "gc: orphan registration raced the delete of {}",
                    key.as_path()
                )));
                continue;
            }
            match result {
                Ok(()) => tracing::debug!(
                    dependent = %key.as_path(), owner_kind, owner_name,
                    "gc: deleted dangling dependent"
                ),
                Err(e) if e.is_conflict() => tracing::debug!(
                    dependent = %key.as_path(), owner_kind, owner_name,
                    "gc: dependent changed since the LIST; leaving it for the next pass"
                ),
                Err(e) if e.is_not_found() => {}
                Err(e) => {
                    tracing::debug!(
                        dependent = %key.as_path(), error = %e,
                        "gc: dependent delete failed; other dependents continue"
                    );
                    first_err.get_or_insert(e);
                }
            }
        }
    }
    // Only a COMPLETE pass (every LIST and every delete decision succeeded)
    // may conclude that an intent protects nothing anymore -- and only for
    // the generation this pass judged (issue 2).
    if first_err.is_none() {
        intents.prune_unmatched(pass, &matched);
    }
    match first_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// True when a deleted `kind` can own GC-swept dependents. Only managed
/// owner kinds are authoritative for the sweep; a Build / Pod / Agent
/// deletion can never cascade (unknown owner kinds are skipped below).
pub(crate) fn is_gc_owner_kind(kind: &str) -> bool {
    MANAGED_OWNER_KINDS.contains(&kind)
}

/// Synchronous PRE-apply half of the owner-DELETE handoff (Q20): register
/// the orphan intent BEFORE the informer removes the owner from its cache
/// (and before any task is spawned), so a backstop sweep that runs in that
/// window already skips the dependents. Returns true for an Orphan delete of
/// a managed owner kind.
///
/// The runner calls this from the informer's pre-apply hook (`PreApplyHook`);
/// the intent is PENDING until [`handle_owner_deleted`] (post-apply)
/// activates it. Direct callers of [`handle_owner_deleted`] get the same
/// guarantee from that function (it activates -- i.e. registers as applied
/// -- before its first await).
pub(crate) fn register_orphan_delete(caches: &Arc<Caches>, owner: &Value) -> bool {
    // Only a MANAGED owner kind can leave GC-owned dependents (unknown owner
    // kinds are skipped by [`sweep`] anyway). Returning here keeps a deleted
    // Build / Pod / Agent from running a full-cluster pass that could never
    // delete anything -- the pipeline history GC (T8.3) deletes many
    // children per pass, so the no-op work would amplify badly.
    let kind = owner.get("kind").and_then(Value::as_str).unwrap_or("");
    if !kind.is_empty() && !is_gc_owner_kind(kind) {
        return false;
    }
    if !is_orphaned(owner) {
        return false;
    }
    let Some(identity) = gc_orphan::identity_of(owner) else {
        return false;
    };
    caches.orphan_intents.pre_register(identity);
    true
}

/// Owner-DELETE hook (POST-apply: the owner is already out of the cache):
/// orphan (strip matching ownerReferences) or cascade. Fire-and-forget by
/// design -- the runner hands it to the leadership task set from the
/// informer's sync event handler (`runner_worker::spawn_gc_on_delete`), so
/// failures are logged, not propagated, and leadership loss aborts it.
pub async fn handle_owner_deleted(client: &Arc<dyn Client>, caches: &Arc<Caches>, owner: &Value) {
    let kind = owner.get("kind").and_then(Value::as_str).unwrap_or("");
    if !kind.is_empty() && !is_gc_owner_kind(kind) {
        return;
    }
    if is_orphaned(owner) {
        let Some(identity) = gc_orphan::identity_of(owner) else {
            return;
        };
        // Activation: the pre-apply hook registered the intent as PENDING
        // (owner still cached); now that the cache no longer holds the
        // owner, mark it APPLIED so `prune_stale` may judge it again.
        // Idempotent, and a direct caller (no informer hook) gets an
        // applied intent here all the same.
        caches.orphan_intents.activate(identity.clone());
        // A replayed event (or the backstop poke) may already own the retry
        // loop; then this task has nothing to do.
        if caches.orphan_intents.try_begin(&identity) {
            gc_orphan::run_worker(client.clone(), caches.clone(), identity).await;
        }
    } else if let Err(e) = sweep(client, caches).await {
        tracing::warn!(error = %e, "gc: cascade sweep failed (backstop follows)");
    }
}

/// True when the deleted owner requested Orphan propagation (Q20).
pub(crate) fn is_orphaned(owner: &Value) -> bool {
    owner
        .get("metadata")
        .and_then(|m| m.get("annotations"))
        .and_then(|a| a.get(ORPHAN_ANNOTATION))
        .and_then(Value::as_str)
        == Some("Orphan")
}

/// Remove the controller ownerReference matching `(kind, name[, uid])` in
/// place. Returns true when the array shrank. Pure (unit-tested).
pub(crate) fn strip_controller_owner_ref(
    obj: &mut Value,
    kind: &str,
    owner_name: &str,
    uid: &str,
) -> bool {
    let Some(refs) = obj
        .pointer_mut("/metadata/ownerReferences")
        .and_then(Value::as_array_mut)
    else {
        return false;
    };
    let before = refs.len();
    let matches = |r: &Value| {
        let r_uid = r.get("uid").and_then(Value::as_str).unwrap_or("");
        let by_uid = !uid.is_empty() && r_uid == uid;
        let by_identity = r.get("kind").and_then(Value::as_str) == Some(kind)
            && r.get("name").and_then(Value::as_str) == Some(owner_name);
        by_uid || by_identity
    };
    refs.retain(|r| !(r.get("controller").and_then(Value::as_bool) == Some(true) && matches(r)));
    before != refs.len()
}

/// Cache lookup for one managed owner kind: the cached owner object (the
/// sweep needs `/metadata/uid`, not just existence). The kind -> store
/// mapping lives on [`Caches::owner_store`] so the authority test and this
/// lookup can never drift apart.
fn cached_owner(caches: &Caches, kind: &str, ns: &str, owner_name: &str) -> Option<Value> {
    caches
        .owner_store(kind)?
        .get(ns, owner_name)
        .map(|o| o.as_ref().clone())
}

/// A4: does the cached owner satisfy the dependent's ownerReference uid?
///
/// An ownerReference without a uid (or an owner object stored without one)
/// falls back to the kind+name identity that placed it in the cache -- the
/// same convention as [`crate::controllers::owned_by`]. Pure (unit-tested).
pub(crate) fn owner_alive(cached_owner: &Value, owner_uid: &str) -> bool {
    if owner_uid.is_empty() {
        return true;
    }
    cached_owner
        .pointer("/metadata/uid")
        .and_then(Value::as_str)
        .is_some_and(|uid| uid == owner_uid)
}

/// `owner_in_cache` == a live owner (A4: same name AND same uid).
fn owner_in_cache(
    caches: &Caches,
    kind: &str,
    ns: &str,
    owner_name: &str,
    owner_uid: &str,
) -> bool {
    cached_owner(caches, kind, ns, owner_name).is_some_and(|o| owner_alive(&o, owner_uid))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::StorageClient;
    // Q42: the workflow builders moved to the arust-workflow engine.
    use serde_json::json;
    use std::sync::Arc;
    use storage::{EmbeddedStorage, StoredEntry, WatchEvent};
    use workflow_engine::agent::build_agent;
    use workflow_engine::plan::{PlannedStep, StepTarget};

    #[test]
    fn managed_owner_kind_table() {
        for kind in MANAGED_OWNER_KINDS {
            assert!(matches!(
                kind,
                "Deployment"
                    | "ReplicaSet"
                    | "Service"
                    | "StatefulSet"
                    | "DaemonSet"
                    | "Workflow"
                    | "CronWorkflow"
                    | "ServicePipeline"
            ));
        }
        assert!(!MANAGED_OWNER_KINDS.contains(&"Node"));
        assert!(!MANAGED_OWNER_KINDS.contains(&("Job")));
        // The owner-DELETE hook only sweeps for managed owner kinds: a
        // deleted Build (T8.3 history GC deletes many per pass) is a no-op.
        assert!(is_gc_owner_kind("ServicePipeline"));
        assert!(is_gc_owner_kind("Deployment"));
        assert!(!is_gc_owner_kind("Build"));
        assert!(!is_gc_owner_kind("Pod"));
    }

    #[test]
    fn dependent_kinds_are_the_sweep_universe() {
        assert_eq!(DEPENDENT_KINDS.len(), 10);
        assert!(DEPENDENT_KINDS.contains(&("init-pro.io", "llms")));
        assert!(DEPENDENT_KINDS.contains(&("", "pods")));
        assert!(DEPENDENT_KINDS.contains(&("apps", "replicasets")));
        assert!(DEPENDENT_KINDS.contains(&("", "endpoints")));
        // A3: PVCs are Retain -- a StatefulSet delete must NOT cascade to
        // its claims, so they stay out of the sweep universe.
        assert!(!DEPENDENT_KINDS.contains(&("", "persistentvolumeclaims")));
        assert!(DEPENDENT_KINDS.contains(&("apps", "controllerrevisions")));
        assert!(DEPENDENT_KINDS.contains(&("argoproj.io", "workflows")));
        assert!(DEPENDENT_KINDS.contains(&("init-pro.io", "agents")));
        assert!(DEPENDENT_KINDS.contains(&("init-pro.io", "builds")));
        // T8.5/Q58: the canary Deployment/Service children a pipeline owns.
        assert!(DEPENDENT_KINDS.contains(&("apps", "deployments")));
        assert!(DEPENDENT_KINDS.contains(&("", "services")));
        // The drain kinds (namespace.rs) are a superset for teardown; the
        // sweep universe only needs owner-carrying kinds.
        for kind in DEPENDENT_KINDS {
            assert!(!kind.0.is_empty() || !kind.1.is_empty());
        }
    }

    /// A3 regression: StatefulSet claims are Retain (upstream
    /// `persistentVolumeClaimRetentionPolicy` default) -- a sweep must never
    /// delete a PVC, even one whose controller ownerReference is dangling.
    #[tokio::test]
    async fn sweep_never_deletes_statefulset_claims() {
        let client: Arc<dyn Client> =
            Arc::new(StorageClient::new(Arc::new(EmbeddedStorage::new())));
        let pvc_key = Key::new("", "persistentvolumeclaims", "default", "data-web-0");
        client
            .create(
                &pvc_key,
                json!({"apiVersion": "v1", "kind": "PersistentVolumeClaim",
                       "metadata": {"name": "data-web-0", "namespace": "default",
                                    "ownerReferences": [{"kind": "StatefulSet", "name": "web",
                                                         "uid": "u-sts", "controller": true}]},
                       "spec": {}}),
            )
            .await
            .unwrap();
        let caches = Arc::new(Caches::new());
        caches.mark_all_synced();
        sweep(&client, &caches).await.unwrap();
        assert!(
            client.get(&pvc_key).await.unwrap().is_some(),
            "A3: PVCs must survive their StatefulSet (Retain)"
        );
    }

    #[test]
    fn unknown_owner_kind_is_recognized_as_unmanaged() {
        // sweep()'s guard expressed through the table: a Job-owned pod must
        // never be judged by these caches.
        assert!(!MANAGED_OWNER_KINDS.contains(&"Job"));
        let caches = Caches::new();
        assert!(!owner_in_cache(&caches, "Job", "default", "any", ""));
    }

    /// A4: the uid comparison is the identity test; an ownerReference (or a
    /// cached object) without a uid falls back to kind+name, matching
    /// `owned_by`.
    #[test]
    fn owner_alive_requires_the_same_uid() {
        let owner = json!({"metadata": {"name": "web", "uid": "u-new"}});
        assert!(owner_alive(&owner, "u-new"));
        assert!(!owner_alive(&owner, "u-old"));
        // No uid on the reference -> name identity is all we have.
        assert!(owner_alive(&owner, ""));
        // Reference names a uid the cached object does not carry -> stale.
        assert!(!owner_alive(&json!({"metadata": {"name": "web"}}), "u-new"));
    }

    /// A4 regression: an owner deleted and recreated under the same name is
    /// a different object -- its predecessor's dependents must be swept,
    /// while a dependent pointing at the live uid survives.
    #[tokio::test]
    async fn sweep_compares_the_owner_uid_not_only_the_name() {
        let client: Arc<dyn Client> =
            Arc::new(StorageClient::new(Arc::new(EmbeddedStorage::new())));
        let caches = Arc::new(Caches::new());
        caches.mark_all_synced();
        caches
            .deployments
            .apply_event(&WatchEvent::Put(Arc::new(StoredEntry {
                key: "/registry/deployments/default/web".into(),
                value: json!({"apiVersion": "apps/v1", "kind": "Deployment",
                          "metadata": {"name": "web", "namespace": "default",
                                       "uid": "u-new"}}),
                create_revision: 1,
                mod_revision: 1,
                version: 1,
            })));
        let rs_key = Key::new("apps", "replicasets", "default", "web-1");
        client
            .create(
                &rs_key,
                json!({"apiVersion": "apps/v1", "kind": "ReplicaSet",
                       "metadata": {"name": "web-1", "namespace": "default",
                                    "ownerReferences": [{"kind": "Deployment", "name": "web",
                                                         "uid": "u-old", "controller": true}]}}),
            )
            .await
            .unwrap();
        sweep(&client, &caches).await.unwrap();
        assert!(
            client.get(&rs_key).await.unwrap().is_none(),
            "A4: a same-name owner with a new uid must not keep stale dependents"
        );

        // Same uid -> the owner is really there: the dependent survives.
        let live_key = Key::new("apps", "replicasets", "default", "web-2");
        client
            .create(
                &live_key,
                json!({"apiVersion": "apps/v1", "kind": "ReplicaSet",
                       "metadata": {"name": "web-2", "namespace": "default",
                                    "ownerReferences": [{"kind": "Deployment", "name": "web",
                                                         "uid": "u-new", "controller": true}]}}),
            )
            .await
            .unwrap();
        sweep(&client, &caches).await.unwrap();
        assert!(
            client.get(&live_key).await.unwrap().is_some(),
            "a dependent owned by the live uid is kept"
        );
    }

    #[test]
    fn orphan_annotation_detection() {
        let orphan = json!({"kind": "Deployment", "metadata": {
            "annotations": {"init-pro.io/deletion-propagation": "Orphan"}}});
        assert!(is_orphaned(&orphan));
        let cascade = json!({"kind": "Deployment", "metadata": {
            "annotations": {"init-pro.io/deletion-propagation": "Background"}}});
        assert!(!is_orphaned(&cascade));
        assert!(!is_orphaned(&json!({"kind": "Deployment", "metadata": {}})));
    }

    #[test]
    fn strip_owner_ref_removes_only_the_controller_match() {
        let mut rs = json!({"metadata": {"name": "web-1", "ownerReferences": [
            {"kind": "Deployment", "name": "web", "uid": "", "controller": true},
            {"kind": "Whatever", "name": "other", "controller": false},
        ]}});
        assert!(strip_controller_owner_ref(&mut rs, "Deployment", "web", ""));
        assert_eq!(
            rs.pointer("/metadata/ownerReferences").unwrap(),
            &json!([{"kind": "Whatever", "name": "other", "controller": false}])
        );
        // Idempotent on a second pass.
        assert!(!strip_controller_owner_ref(
            &mut rs,
            "Deployment",
            "web",
            ""
        ));
    }

    #[test]
    fn strip_owner_ref_matches_by_uid_when_present() {
        let mut pod = json!({"metadata": {"ownerReferences": [
            {"kind": "ReplicaSet", "name": "renamed", "uid": "u1", "controller": true},
        ]}});
        assert!(strip_controller_owner_ref(
            &mut pod,
            "ReplicaSet",
            "old-name",
            "u1"
        ));
        assert_eq!(
            pod.pointer("/metadata/ownerReferences").unwrap(),
            &json!([])
        );
    }

    #[test]
    fn strip_owner_ref_without_references_is_a_noop() {
        let mut bare = json!({"metadata": {"name": "x"}});
        assert!(!strip_controller_owner_ref(
            &mut bare,
            "Deployment",
            "web",
            ""
        ));
    }

    /// A5/Q35 acceptance: an `init-pro.io/agents` Agent child carrying a
    /// Workflow controller ownerReference is swept exactly when the owner
    /// left the informer caches (empty workflow cache -> deleted; owner
    /// present -> survives). Real `EmbeddedStorage` + `StorageClient`, no
    /// runner harness needed -- `sweep` is the cascade entry point.
    #[tokio::test]
    async fn sweep_cascades_agent_children_only_when_the_owner_is_gone() {
        let store = Arc::new(EmbeddedStorage::new());
        let client: Arc<dyn Client> = Arc::new(StorageClient::new(store));
        let ns = "default";
        let child_key = Key::new("init-pro.io", "agents", ns, "ask-wf-0-ask");
        let wf = json!({
            "apiVersion": "argoproj.io/v1alpha1",
            "kind": "Workflow",
            "metadata": {"name": "ask-wf", "namespace": ns, "uid": "u-wf"},
            "spec": {"entrypoint": "main"},
        });
        let step = PlannedStep {
            node_name: "ask-wf[0].ask".into(),
            template_name: "tmpl".into(),
            pod_name: "ask-wf-0-ask".into(),
            template: json!({"agent": {"prompt": "p"}}),
            target: StepTarget::Agent,
        };
        let agent = build_agent(&wf, ns, "u-wf", &step);
        assert_eq!(agent["metadata"]["ownerReferences"][0]["kind"], "Workflow");

        // Case 1: the owner is NOT in the caches -> the Agent is an orphan.
        client.create(&child_key, agent.clone()).await.unwrap();
        let caches = Arc::new(Caches::new());
        caches.mark_all_synced();
        assert!(caches.workflows.get(ns, "ask-wf").is_none());
        sweep(&client, &caches).await.unwrap();
        assert!(client.get(&child_key).await.unwrap().is_none());

        // Case 2: the owner IS in the workflow cache -> the Agent survives.
        client.create(&child_key, agent).await.unwrap();
        caches
            .workflows
            .apply_event(&WatchEvent::Put(Arc::new(StoredEntry {
                key: format!("/registry/argoproj.io/workflows/{ns}/ask-wf"),
                value: wf,
                create_revision: 1,
                mod_revision: 1,
                version: 1,
            })));
        assert!(caches.workflows.get(ns, "ask-wf").is_some());
        sweep(&client, &caches).await.unwrap();
        let survivor = client.get(&child_key).await.unwrap();
        assert!(survivor.is_some(), "agent must survive a live owner");
        assert_eq!(
            survivor.unwrap()["metadata"]["labels"]["workflows.argoproj.io/workflow"],
            "ask-wf"
        );
    }

    /// A2 regression: on a cold start (or right after a leader move) the
    /// owner caches have not LISTed yet. An owner that exists in storage
    /// but is absent from the empty cache must NOT be treated as deleted.
    #[tokio::test]
    async fn cold_cache_never_sweeps_live_dependents() {
        let client: Arc<dyn Client> =
            Arc::new(StorageClient::new(Arc::new(EmbeddedStorage::new())));
        let dep_key = Key::new("apps", "deployments", "default", "web");
        let rs_key = Key::new("apps", "replicasets", "default", "web-1");
        client
            .create(
                &dep_key,
                json!({"apiVersion": "apps/v1", "kind": "Deployment",
                       "metadata": {"name": "web", "namespace": "default", "uid": "u-web"}}),
            )
            .await
            .unwrap();
        client
            .create(
                &rs_key,
                json!({"apiVersion": "apps/v1", "kind": "ReplicaSet",
                       "metadata": {"name": "web-1", "namespace": "default",
                                    "ownerReferences": [{"kind": "Deployment", "name": "web",
                                                         "uid": "u-web", "controller": true}]}}),
            )
            .await
            .unwrap();

        let caches = Arc::new(Caches::new());
        // Start authoritative, then simulate a re-LIST in flight for the
        // Deployment plane only: every OTHER owner view stays authoritative,
        // so the pass really runs and the per-kind A2 guard is what keeps
        // the dependent alive.
        caches.mark_all_synced();
        caches.deployments.mark_unsynced();
        sweep(&client, &caches).await.unwrap();
        assert!(
            client.get(&rs_key).await.unwrap().is_some(),
            "A2: an unsynced cache must never delete a live dependent"
        );

        // Once the LIST has landed (and the owner really is gone), the
        // backstop resumes normal service.
        caches.deployments.mark_synced();
        sweep(&client, &caches).await.unwrap();
        assert!(
            client.get(&rs_key).await.unwrap().is_none(),
            "synced caches still reap dangling dependents"
        );
    }
}
