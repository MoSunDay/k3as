//! Server-Side Apply HTTP handler — TODO **T1.2c**.
//!
//! Dispatched from the PUT/PATCH item handlers when Content-Type is
//! `application/apply-patch+yaml`. Delegates the core algorithm to
//! [`api::apply`].
//!
//! Note: only JSON bodies are accepted in this sprint (the `+yaml` suffix in
//! the content-type is for kubectl wire-compatibility; YAML parsing is
//! deferred to a later TODO).
//!
//! **Second-round review**: apply shares the main-resource write guards --
//! strict `metadata.resourceVersion` typing (`400`), an explicit RV as the
//! CAS precondition (stale -> `409`, zero writes; `400` on a create), the
//! server-owned deletion-state guards (`crate::deletion`: no client-added /
//! altered / cleared `deletionTimestamp`, no finalizer added to a
//! terminating object, uid fence), the wire-only RV stripped before the raw
//! write, and the finalizer-completion sweep (`item::finalize_if_complete`)
//! after a successful update.
//!
//! **Third-round review (P1)**: the applied config is checked against the
//! request BEFORE it is stamped (a different `metadata.name` / `kind` /
//! `apiVersion` or a non-object `metadata` is a `400`, zero reads/writes),
//! and the FINAL merged object -- post-merge, post-prune -- must pass the
//! identity fence (URL name + uid, `422`) and `api::validate::admit` again
//! before the write, so the ownership prune can no longer produce an
//! out-of-subset object the early check never saw.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::Value;

use api::apply::{apply_object, set_managed_fields, ApplyOptions};
use api::patch::PatchStrategy;

use crate::error::{storage_error, ApiError};
use crate::item::finalize_if_complete;
use crate::item_delete::forget_node_tunnel;
use crate::pod_workspace;
use crate::service;
use crate::service_ip;
use crate::state::{
    check_type_meta, check_url_name, item_key, normalize_metadata_shape, require_final_identity,
    resolve, resource_revision, set_namespace, set_resource_version, set_type_meta,
    strip_resource_version, AppState, Loc,
};

/// Query parameters for the write routes (`?fieldManager=&force=&dryRun=`).
///
/// Shared by server-side apply, PUT replace, PATCH, the `status`
/// subresources and `pods/binding`: `dryRun` must be captured on EVERY
/// write route so it can never be silently ignored (a `?dryRun=All` on a
/// non-DELETE route is `400 Unsupported`, see [`crate::dry_run`] -- the
/// pre-fix behavior performed the real write).
#[derive(Debug, Default, Deserialize)]
pub(crate) struct ApplyQuery {
    #[serde(default, rename = "fieldManager")]
    pub field_manager: Option<String>,
    #[serde(default)]
    pub force: Option<bool>,
    #[serde(default, rename = "fieldValidation")]
    #[allow(dead_code)]
    pub field_validation: Option<String>,
    /// `?dryRun=` (upstream `[]string`). Strictly typed: a malformed value
    /// and a repeated key are both rejected by the extractor / the guard.
    #[serde(default, rename = "dryRun")]
    pub dry_run: crate::item_delete_reply::DryRunValues,
}

/// Returns true when the content-type indicates a server-side apply request.
pub(crate) fn is_apply_ct(ct: &str) -> bool {
    ct.contains("apply-patch")
}

/// Execute server-side apply for a single item.
pub(crate) async fn do_apply(
    st: &AppState,
    loc: &Loc,
    name: &str,
    mut body: Value,
    query: &ApplyQuery,
) -> Response {
    let res = match resolve(&st.registry, &loc.group, &loc.version, &loc.resource) {
        Some(r) => r,
        None => return ApiError::NotFoundResource.into_response(),
    };
    if res.scope.is_namespaced() != loc.namespace.is_some() {
        return ApiError::NotFoundResource.into_response();
    }

    let key = item_key(loc, &res, name);
    let field_manager = query.field_manager.as_deref().unwrap_or("init-pro");
    let force = query.force.unwrap_or(false);

    // Third-round review (P1): the body must name the object on the URL and
    // the resource served by it BEFORE anything is stamped -- the old path
    // overwrote a different `metadata.name` with the URL name, retyped a
    // foreign `kind`/`apiVersion`, and persisted a non-object `metadata`
    // verbatim (an SSA create with `"metadata":"x"` was broadcast without a
    // name or uid). All three are client errors (400) with zero reads /
    // writes; `metadata: null` is the zero value (removed, then stamped).
    if let Err(message) = check_type_meta(&body, &res.api_version, &res.kind) {
        return ApiError::BadRequest(message).into_response();
    }
    if let Err(message) = check_url_name(&body, name) {
        return ApiError::BadRequest(message).into_response();
    }
    if let Err(message) = normalize_metadata_shape(&mut body) {
        return ApiError::BadRequest(message).into_response();
    }
    if res.kind == "Secret" {
        if let Err(message) = crate::secret::normalize_secret(&mut body) {
            return ApiError::Invalid {
                kind: res.kind.clone(),
                message,
            }
            .into_response();
        }
    }

    // Normalise the desired body: stamp name, namespace, type meta.
    set_object_name(&mut body, name);
    if let Some(ns) = &loc.namespace {
        set_namespace(&mut body, ns);
    }
    set_type_meta(&mut body, &res.api_version, &res.kind);

    // Strict RV wire typing (review fix): a malformed `metadata.resourceVersion`
    // is a `400 Invalid` BEFORE any read or write (the old path persisted it
    // verbatim into the raw blob). `null` / `""` mean "no precondition".
    let requested_rv = match resource_revision(&body) {
        Ok(revision) => revision,
        Err(message) => {
            return ApiError::InvalidValue {
                kind: res.kind.clone(),
                name: name.to_string(),
                message,
            }
            .into_response()
        }
    };
    // `deletionTimestamp: null` is the zero value (never persisted as a stamp).
    crate::deletion::normalize_null_timestamp(&mut body);

    // Phase 3 admission (T4.15/T7.2, Q60/Q61): the same validation seam as
    // create (`crate::collection::do_create`) runs on every apply so SSA
    // cannot bypass it.
    if let Err(message) = api::validate::admit(&loc.group, &res.kind, &body) {
        return ApiError::Invalid {
            kind: res.kind.clone(),
            message,
        }
        .into_response();
    }

    // T7.5 (Q43): per-Pod anyhome defaulting runs on EVERY apply, not just
    // the created branch — SSA deletes fields a field-manager owns but omits
    // from its new config, so injecting only at creation would strip the
    // volumes on that manager's next apply. Pre-merging the injection into
    // the applied body keeps exactly one owner-consistent copy (the name /
    // path / mountPath dedup in pod_workspace keeps it idempotent).
    if res.kind == "Pod" {
        if let Err(message) = pod_workspace::prepare(st.workspace_nfs.as_deref(), &mut body) {
            return ApiError::Invalid {
                kind: res.kind.clone(),
                message,
            }
            .into_response();
        }
    }

    // Read live object.
    let live_entry = match st.store.get(&key).await {
        Ok(opt) => opt,
        Err(e) => return storage_error(e, &res.kind, name).into_response(),
    };

    // Second-round review (P1): the server-owned deletion state is guarded
    // against the live object BEFORE the merge -- an apply may not add a
    // `deletionTimestamp` to a live object (`400`), alter a terminating
    // object's stamp (`409`), add a finalizer to a terminating object
    // (`409`) or persist a malformed finalizer list (`400`). An omitted /
    // `null` stamp is "no opinion" (the stored one survives the merge). The
    // stamp never enters the managed-fields ownership model (it is not a
    // client-managed field), so a legal repeat of the stored stamp is
    // dropped from the applied config instead of being owned by the manager.
    let live_value = live_entry.as_ref().map(|e| &e.value);
    let zero = serde_json::json!({});
    let stored_ref = live_value.unwrap_or(&zero);
    if let Err(violation) = crate::deletion::guard_finalizers(live_value, &body) {
        return crate::deletion::finalizer_violation(violation, &res.kind, name).into_response();
    }
    if let Err(violation) = crate::deletion::guard_timestamp(stored_ref, &body) {
        return crate::deletion::timestamp_violation(violation, &res.kind, name).into_response();
    }
    if let Some(meta) = body.get_mut("metadata").and_then(Value::as_object_mut) {
        meta.remove("deletionTimestamp");
    }
    if crate::deletion::uid_mismatch(stored_ref, &body) {
        return ApiError::Conflict {
            kind: res.kind.clone(),
            name: name.to_string(),
        }
        .into_response();
    }

    let opts = ApplyOptions {
        field_manager: field_manager.to_string(),
        force,
        api_version: res.api_version.clone(),
        time: None, // RFC-3339 timestamp deferred
        // Main-resource apply: the `(manager, Apply, None)` identity. A
        // manager's `status`-subresource entry is a different owner.
        subresource: None,
    };
    let strategy = PatchStrategy::kubernetes_defaults();
    let result = apply_object(
        live_entry.as_ref().map(|e| &e.value),
        &body,
        &opts,
        &strategy,
    );

    // Conflict -> 409.
    if !result.conflicts.is_empty() {
        return ApiError::ApplyConflict {
            kind: res.kind,
            name: name.to_string(),
            conflicts: result
                .conflicts
                .iter()
                .map(|c| (c.path.clone(), c.manager.clone()))
                .collect(),
        }
        .into_response();
    }

    let mut value = result.value;
    set_type_meta(&mut value, &res.api_version, &res.kind);
    set_managed_fields(&mut value, result.managed_fields);

    // Defensive re-check on the FINAL applied object (a legacy manager that
    // owns `f:metadata/f:deletionTimestamp` could otherwise prune the stored
    // stamp on its next apply -- the server-owned stamp is restored, never
    // lost; a stamp that still differs / appears here is a client change).
    if let Err(violation) = crate::deletion::guard_finalizers(live_value, &value) {
        return crate::deletion::finalizer_violation(violation, &res.kind, name).into_response();
    }
    match crate::deletion::guard_timestamp(stored_ref, &value) {
        Ok(None) => {}
        Ok(Some(stored_ts)) => {
            // A body that cannot hold the stamp is malformed metadata: a
            // client error (400), never an internal one (review fix).
            if let Err(message) = crate::deletion::set_stamp(&mut value, &stored_ts) {
                return ApiError::BadRequest(message).into_response();
            }
        }
        Err(violation) => {
            return crate::deletion::timestamp_violation(violation, &res.kind, name)
                .into_response();
        }
    }
    // The uid fence's other half: a manager that once owned `f:metadata/f:uid`
    // and now omits it would prune it through the merge -- the stored,
    // server-assigned uid survives (a create has no stored uid: assigned
    // below). A different uid was already rejected above.
    if let Err(message) = crate::deletion::preserve_uid(stored_ref, &mut value) {
        return ApiError::BadRequest(message).into_response();
    }
    // The Orphan propagation marker is server-owned (Q20): an apply that
    // drops or rewrites the marker a terminating object carries would make
    // the later finalizer-completion DELETE event lose its Orphan
    // propagation (the GC would cascade instead of orphaning). A stored
    // marker is restored; a client-introduced one is rejected.
    if let Err(message) = crate::item_orphan::guard_orphan_marker(live_value, &mut value) {
        return ApiError::BadRequest(message).into_response();
    }

    // Third-round review (P1): the FINAL merged object must carry its
    // identity -- the URL name and a uid (assigned on create, carried from
    // the stored object above; a legacy stored object without one gets it
    // assigned here). A final object without either is a malformed body that
    // slipped through (never a valid write): `422`, zero writes.
    super::state::ensure_object_uid(&mut value);
    if let Err(message) = require_final_identity(&value, name) {
        return ApiError::Invalid {
            kind: res.kind.clone(),
            message,
        }
        .into_response();
    }

    // S52-D0 (T4.3 Scope C follow-up / Q44): Service write-path admission —
    // the FINAL applied object (post-merge) is validated against the
    // currently stored object (if any) BEFORE the write: a set
    // clusterIP/nodePort is immutable (change or drop -> 422), otherwise
    // the create-path judgment (validate-or-allocate) runs — which also
    // closes the gap where an apply-created Service previously skipped
    // allocation entirely.
    if res.kind == "Service" {
        let old = live_entry.as_ref().map(|e| &e.value);
        if let Err(err) =
            service_ip::validate_on_write(&st.store, &key, old, &mut value, &st.service_cidr).await
        {
            return service::error_response(err, &res.kind);
        }
    }

    // The `kubernetes` finalizer is server-owned on a Namespace -- re-added
    // on the SSA create AND update paths exactly like POST/PUT/PATCH
    // (`collection::ensure_namespace_finalizer`): an apply that omits it,
    // clears the list or stops managing it never skips the namespace
    // controller's drain.
    if res.kind == "Namespace" {
        crate::collection::ensure_namespace_finalizer(&mut value);
    }
    if res.kind == "Secret" {
        if let Err(message) = crate::secret::normalize_secret(&mut value) {
            return ApiError::Invalid {
                kind: res.kind.clone(),
                message,
            }
            .into_response();
        }
    }

    // Third-round review (P1): admission runs AGAIN on the FINAL merged
    // object. The early check above only sees the applied config; the merge
    // and the ownership prune act on the stored object, so a manager that
    // stops owning a field it had introduced (e.g. the `init-pro.io/rootfs`
    // annotation a GPU-requesting Pod requires, Q60/Q61) would otherwise
    // yield an out-of-subset object the create-path gate admits no other
    // way. `422 Invalid`, zero writes.
    if let Err(message) = api::validate::admit(&loc.group, &res.kind, &value) {
        return ApiError::Invalid {
            kind: res.kind.clone(),
            message,
        }
        .into_response();
    }

    if result.created {
        // Upstream parity: a create carrying a `metadata.resourceVersion` is
        // a `400` (`resourceVersion should not be set on objects to be
        // created`) -- never a silently ignored precondition.
        if requested_rv.is_some() {
            return ApiError::BadRequest(
                "metadata.resourceVersion: Invalid value: must be empty on create".into(),
            )
            .into_response();
        }
        super::state::ensure_object_uid(&mut value);
        // The RV is wire-only (Q10): the raw storage blob must not persist the
        // caller's precondition (review fix -- PUT/POST/SSA strip too).
        strip_resource_version(&mut value);
        match st.store.create(&key, value).await {
            Ok(entry) => {
                let entry = if res.kind == "Service" {
                    // The create-path CAS self-heal precedent (collection.rs).
                    let entry = service::heal_nodeport_collision(&st.store, &key, entry).await;
                    service_ip::heal_clusterip_collision(&st.store, &key, entry, &st.service_cidr)
                        .await
                } else {
                    entry
                };
                let mut v = entry.value;
                set_resource_version(&mut v, entry.mod_revision);
                (StatusCode::CREATED, Json(v)).into_response()
            }
            Err(e) => storage_error(e, &res.kind, name).into_response(),
        }
    } else {
        // Strict RV precondition: an explicit caller RV must match the live
        // revision (stale -> the exact storage `409`, zero writes); it then
        // IS the storage CAS revision. No caller RV -> CAS on the revision
        // just read (never `None`: a lost race must surface, not overwrite).
        let live = live_entry.as_ref().expect("apply update has a live entry");
        if let Some(expected) = requested_rv {
            if expected != live.mod_revision {
                return storage_error(
                    storage::StorageError::Conflict {
                        key: key.as_path(),
                        expected: Some(expected),
                        have: Some(live.mod_revision),
                    },
                    &res.kind,
                    name,
                )
                .into_response();
            }
        }
        let if_revision = Some(requested_rv.unwrap_or(live.mod_revision));
        // The RV is wire-only (Q10): the raw storage blob must not persist the
        // caller's precondition (review fix -- PUT/POST/SSA strip too).
        strip_resource_version(&mut value);
        match st.store.update(&key, value, if_revision).await {
            Ok(entry) => {
                let entry = if res.kind == "Service" {
                    // The create-path CAS self-heal precedent (collection.rs).
                    let entry = service::heal_nodeport_collision(&st.store, &key, entry).await;
                    service_ip::heal_clusterip_collision(&st.store, &key, entry, &st.service_cidr)
                        .await
                } else {
                    entry
                };
                // Finalizer completion IS a hard delete (review fix: SSA
                // clearing the last finalizer of a terminating object must
                // complete the delete exactly as PUT/PATCH do) -- and a Node
                // that left the API takes its tunnel state with it (A8/Q65).
                if finalize_if_complete(st, &key, &entry).await {
                    forget_node_tunnel(st, &res, name);
                }
                let mut v = entry.value;
                set_resource_version(&mut v, entry.mod_revision);
                (StatusCode::OK, Json(v)).into_response()
            }
            Err(e) => storage_error(e, &res.kind, name).into_response(),
        }
    }
}

/// Set `metadata.name` on a JSON object (creating metadata if absent).
fn set_object_name(value: &mut Value, name: &str) {
    if let Some(obj) = value.as_object_mut() {
        let meta = obj
            .entry("metadata")
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
        if let Some(m) = meta.as_object_mut() {
            m.insert("name".into(), Value::String(name.to_string()));
        }
    }
}
