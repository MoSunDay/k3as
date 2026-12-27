//! REST per-item handlers: get / replace / patch (T1.2b + T1.2c)
//! — the shared `do_*` logic the axum wrappers in [`crate::item_http`]
//! delegate to (split in **S52-D0**, file-size cap). The DELETE route lives
//! in [`crate::item_delete`] (finalizer-gated soft delete; it reads
//! [`has_finalizers`] here) and the Orphan propagation marker plumbing in
//! [`crate::item_orphan`]; the finalizer-completion sweep this module's
//! PUT/PATCH write path triggers is [`finalize_if_complete`] below.
//!
//! Subroutes (core group `""` + grouped):
//!  - `GET    /<collection>/<name>` -> read one object
//!  - `PUT    /<collection>/<name>` -> replace (honours `metadata.resourceVersion` CAS)
//!    or server-side apply when Content-Type: application/apply-patch+yaml
//!  - `DELETE /<collection>/<name>` -> see [`crate::item_delete`]
//!  - `PATCH  /<collection>/<name>` -> strategic-merge / merge / json-patch
//!    or server-side apply when Content-Type: application/apply-patch+yaml
//!    (a patch without a caller `metadata.resourceVersion` precondition
//!    replays on the newest object after a CAS conflict, bounded — see
//!    [`crate::patch_conflict`]; an explicit RV keeps the immediate 409).
//!    Review fix: the patch target carries the GET-projected RV
//!    (`mod_revision`), a JSON-Patch `test /metadata/resourceVersion` is
//!    checked against it (stale -> 409, zero writes), and the wire-only RV
//!    is stripped before the raw storage write (no stale RV in the blob).
//!
//! **S52-D0** (T4.3 Scope C follow-up / Q44): `do_replace` / `do_patch`
//! run the Service write-path admission (`service_ip::validate_on_write`,
//! immutable-or-validate) on the final mutated object BEFORE the write.
//!
//! **S53** (Q64 review P1-①): as of this sprint `do_patch` also runs
//! `api::validate::admit` on the FINAL merged object — the same
//! cross-resource admission as create/replace, closing the patch-side
//! bypass of the supported-subset gates (e.g. SCTP NetworkPolicy ports).
//!
//! **Third-round review (P2)**: both write paths enforce the request
//! identity (`state::check_type_meta` / `check_url_name` /
//! `normalize_metadata_shape` / `reconcile_namespace`): a body or patched
//! result naming another kind / apiVersion, another object name, a foreign
//! namespace, or carrying a non-object `metadata` is a `400` with zero
//! writes (a PUT body WITHOUT a name still takes the URL name); the FINAL
//! object must pass the identity fence (`require_final_identity`, `422`)
//! and `admit` again before the CAS write.

use axum::body::Body;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::Value;

use crate::error::{storage_error, ApiError};
use crate::item_delete::forget_node_tunnel;
use crate::pod_workspace;
use crate::service;
use crate::service_ip;
use crate::state::{
    check_type_meta, check_url_name, item_key, normalize_metadata_shape, reconcile_namespace,
    require_final_identity, resolve, resource_revision, set_object_name, set_resource_version,
    set_type_meta, strip_resource_version, AppState, Loc,
};

// ---------------------------------------------------------------------------
// Shared logic (do_*)
// ---------------------------------------------------------------------------

pub(crate) async fn do_get(st: &AppState, loc: &Loc, name: &str) -> Response {
    let res = match resolve(&st.registry, &loc.group, &loc.version, &loc.resource) {
        Some(r) => r,
        None => return ApiError::NotFoundResource.into_response(),
    };
    if res.scope.is_namespaced() != loc.namespace.is_some() {
        return ApiError::NotFoundResource.into_response();
    }
    let key = item_key(loc, &res, name);
    match st.store.get_shared(&key).await {
        Ok(Some(entry)) => {
            let bytes = st.wire_cache.get_or_render(&entry);
            match axum::response::Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(bytes))
            {
                Ok(r) => r,
                Err(e) => ApiError::Internal(e.to_string()).into_response(),
            }
        }
        Ok(None) => ApiError::NotFound {
            kind: res.kind,
            name: name.to_string(),
        }
        .into_response(),
        Err(e) => storage_error(e, &res.kind, name).into_response(),
    }
}

pub(crate) async fn do_replace(st: &AppState, loc: &Loc, name: &str, mut body: Value) -> Response {
    let res = match resolve(&st.registry, &loc.group, &loc.version, &loc.resource) {
        Some(r) => r,
        None => return ApiError::NotFoundResource.into_response(),
    };
    if res.scope.is_namespaced() != loc.namespace.is_some() {
        return ApiError::NotFoundResource.into_response();
    }
    let key = item_key(loc, &res, name);
    // A PUT body must be a JSON object: a scalar/array body used to fall
    // through `set_type_meta`/admission as a no-op and replace the stored
    // object with a non-object blob (the same admission bypass the PATCH
    // side closed in `apply_patch`).
    if !body.is_object() {
        return ApiError::BadRequest("the request body must be a JSON object".into())
            .into_response();
    }
    // Third-round review (P2): the body must name the resource served by
    // the URL and the object on it -- a Service body PUT to a ConfigMap URL
    // used to be silently retyped, and a body carrying no (or a different)
    // `metadata.name` was persisted as such (nameless objects break every
    // `ns/name`-keyed informer). A missing / empty name takes the URL name;
    // everything else is a `400` before any read/write. `metadata: null`
    // is the zero value (removed), any other non-object a `400`.
    if let Err(message) = check_type_meta(&body, &res.api_version, &res.kind) {
        return ApiError::BadRequest(message).into_response();
    }
    if let Err(message) = normalize_metadata_shape(&mut body) {
        return ApiError::BadRequest(message).into_response();
    }
    if let Err(message) = check_url_name(&body, name) {
        return ApiError::BadRequest(message).into_response();
    }
    if crate::state::object_name(&body)
        .as_deref()
        .unwrap_or("")
        .is_empty()
    {
        set_object_name(&mut body, name);
    }
    // Strict RV wire typing (review fix): `null` / `""` mean "no
    // precondition", but a malformed value must be a `400 Invalid` BEFORE
    // any read/write -- never a silent unconditional write (the old
    // `.parse().ok()` degraded it to `None`).
    let if_revision = match resource_revision(&body) {
        Ok(revision) => revision,
        Err(message) => {
            return ApiError::InvalidValue {
                kind: res.kind.clone(),
                name: name.to_string(),
                message,
            }
            .into_response();
        }
    };
    set_type_meta(&mut body, &res.api_version, &res.kind);
    // Upstream parity: a replace on a namespaced path owns the namespace.
    // Default it from the URI when the body omits it (kubectl replace/apply
    // bodies routinely do) and reject a mismatch. Without the default the
    // stored object -- and the watch event derived from it -- loses
    // `metadata.namespace`, which desynced every informer cache keyed
    // `ns/name` (the G18 golden hang: Deployment status never rewritten).
    if let Some(ns) = &loc.namespace {
        if let Err(message) = reconcile_namespace(&mut body, ns) {
            return ApiError::BadRequest(message).into_response();
        }
    }
    // T7.5b (Q43, post-review): PUT replace runs the same Pod anyhome
    // defaulting as create/apply. A full-body replace (kubectl replace from
    // a stale manifest) previously bypassed prepare(), silently stripping
    // the injected volumes; re-defaulting here keeps the contract uniform
    // across all three write paths (idempotent by construction).
    // Phase 3 admission (T4.15/T7.2, Q60/Q61) keeps the same uniformity:
    // the create-time validation seam rejects invalid explicit values on
    // replace too.
    if let Err(message) = api::validate::admit(&loc.group, &res.kind, &body) {
        return ApiError::Invalid {
            kind: res.kind.clone(),
            message,
        }
        .into_response();
    }
    if res.kind == "Pod" {
        if let Err(message) = pod_workspace::prepare(st.workspace_nfs.as_deref(), &mut body) {
            return ApiError::Invalid {
                kind: res.kind.clone(),
                message,
            }
            .into_response();
        }
    }
    // Second-round review (P1): every PUT now reads the live object first --
    // the server-owned deletion state (`deletionTimestamp` / `finalizers`)
    // and the uid fence are compared against it, and an explicit caller RV is
    // enforced before any admission (a stale replace is the exact storage
    // `Conflict` with zero writes, and the 409 wins over the Service 422 --
    // golden parity `put-n`). A missing object is the same 404 storage would
    // have produced.
    let stored = match st.store.get(&key).await {
        Ok(Some(cur)) => cur,
        Ok(None) => {
            return ApiError::NotFound {
                kind: res.kind.clone(),
                name: name.to_string(),
            }
            .into_response()
        }
        Err(e) => return storage_error(e, &res.kind, name).into_response(),
    };
    if let Some(expected) = if_revision {
        if expected != stored.mod_revision {
            return storage_error(
                storage::StorageError::Conflict {
                    key: key.as_path(),
                    expected: Some(expected),
                    have: Some(stored.mod_revision),
                },
                &res.kind,
                name,
            )
            .into_response();
        }
    }
    // `metadata.deletionTimestamp` / `metadata.finalizers` are server-owned:
    // a replace may not add a stamp to a live object, alter or clear a
    // terminating object's stamp (an omitted/null stamp restores the stored
    // one), add a finalizer to a terminating object, or persist a malformed
    // finalizer list. `metadata.uid` is immutable (a stale full-body replace
    // for a recreated object must not overwrite the new incarnation).
    if let Err(violation) = crate::deletion::guard_finalizers(Some(&stored.value), &body) {
        return crate::deletion::finalizer_violation(violation, &res.kind, name).into_response();
    }
    match crate::deletion::guard_timestamp(&stored.value, &body) {
        Ok(None) => {}
        Ok(Some(stored_ts)) => {
            // Malformed metadata is a client error (400), never an internal
            // one (review fix: a non-object `metadata` used to answer 500).
            if let Err(message) = crate::deletion::set_stamp(&mut body, &stored_ts) {
                return ApiError::BadRequest(message).into_response();
            }
        }
        Err(violation) => {
            return crate::deletion::timestamp_violation(violation, &res.kind, name).into_response()
        }
    }
    if crate::deletion::uid_mismatch(&stored.value, &body) {
        return ApiError::Conflict {
            kind: res.kind.clone(),
            name: name.to_string(),
        }
        .into_response();
    }
    // The other half of the fence: a body WITHOUT a uid (a hand-written
    // manifest) is "no opinion" -- the stored, server-assigned uid is
    // carried into the persisted body instead of being blanked.
    if let Err(message) = crate::deletion::preserve_uid(&stored.value, &mut body) {
        return ApiError::BadRequest(message).into_response();
    }
    // Third-round review (P2): the final body must carry its identity -- the
    // URL name and a uid (carried from the stored object above; a legacy
    // stored object without one gets it assigned here). `422`, zero writes.
    crate::state::ensure_object_uid(&mut body);
    if let Err(message) = require_final_identity(&body, name) {
        return ApiError::Invalid {
            kind: res.kind.clone(),
            message,
        }
        .into_response();
    }
    // The Orphan propagation marker is server-owned (Q20): a full-body
    // replace that drops it from a terminating object would make the
    // finalizer-completion DELETE event lose its Orphan propagation (the GC
    // would cascade instead of orphaning). A stored marker is restored into
    // the persisted body; a client-introduced one is rejected.
    if let Err(message) = crate::item_orphan::guard_orphan_marker(Some(&stored.value), &mut body) {
        return ApiError::BadRequest(message).into_response();
    }
    // The `kubernetes` finalizer is server-owned on a Namespace (upstream
    // parity with create, `collection::ensure_namespace_finalizer`): a
    // replace that omits it -- or clears the list -- must not let the
    // client skip the namespace controller's drain. Re-added AFTER the
    // client-intent guards above: the terminating-object "no added
    // finalizer" rule polices the CLIENT's list, not the server's own.
    if res.kind == "Namespace" {
        crate::collection::ensure_namespace_finalizer(&mut body);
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
    // S52-D0 (T4.3 Scope C follow-up / Q44): Service write-path admission —
    // the FINAL replace body is validated against the stored object BEFORE
    // the write: a set clusterIP/nodePort is immutable (change or drop ->
    // 422), otherwise the create-path judgment (validate-or-allocate) runs.
    if res.kind == "Service" {
        if let Err(err) = service_ip::validate_on_write(
            &st.store,
            &key,
            Some(&stored.value),
            &mut body,
            &st.service_cidr,
        )
        .await
        {
            return service::error_response(err, &res.kind);
        }
    }
    // Third-round review (P2): admission runs again on the FINAL body (after
    // the server-owned restorations above) so the persisted object is
    // exactly what was validated -- `422 Invalid`, zero writes.
    if let Err(message) = api::validate::admit(&loc.group, &res.kind, &body) {
        return ApiError::Invalid {
            kind: res.kind.clone(),
            message,
        }
        .into_response();
    }
    // The RV is wire-only (Q10): the raw storage blob must not persist the
    // caller's precondition or the GET projection (the PATCH path strips it
    // too, review fix).
    strip_resource_version(&mut body);
    // ALWAYS a CAS (review fix): an explicit caller RV is enforced above and
    // is the storage CAS revision; WITHOUT one the revision of the read that
    // passed every guard above is used -- never `None`. `update(key, .., None)`
    // was a blind write that could overwrite a concurrent DELETE's stamp, a
    // concurrent delete+recreate (new uid!) or any newer revision between the
    // read and the write. A lost race is the exact storage `409 Conflict`
    // with zero writes.
    let cas_revision = Some(if_revision.unwrap_or(stored.mod_revision));
    match st.store.update(&key, body, cas_revision).await {
        Ok(entry) => patch_written(st, &res, &key, name, entry).await,
        Err(e) => storage_error(e, &res.kind, name).into_response(),
    }
}

pub(crate) async fn do_patch(
    st: &AppState,
    loc: &Loc,
    name: &str,
    content_type: &str,
    patch: &[u8],
) -> Response {
    let res = match resolve(&st.registry, &loc.group, &loc.version, &loc.resource) {
        Some(r) => r,
        None => return ApiError::NotFoundResource.into_response(),
    };
    if res.scope.is_namespaced() != loc.namespace.is_some() {
        return ApiError::NotFoundResource.into_response();
    }
    let key = item_key(loc, &res, name);
    // T1.2c follow-up (the "merge-patch 并发 409" defect in
    // plans/init-pro/plan/01-api.md): a PATCH without a caller
    // `metadata.resourceVersion` precondition replays on the newest object
    // after a CAS conflict, bounded by `MAX_PATCH_CONFLICT_RETRIES`; an
    // explicit RV precondition keeps the immediate 409 (upstream apiserver
    // semantics). Each attempt starts from a freshly read JSON object, so
    // concurrent field updates are never lost. The read / project / test /
    // CAS / replay state machine lives in `patch_conflict::replay_patch`
    // (shared with the `nodes/status` subresource); the closure below owns
    // the main-resource "apply the patch + run admission" step.
    let written = crate::patch_conflict::replay_patch(
        st,
        &key,
        &res.kind,
        name,
        content_type,
        patch,
        |mut merged, current| {
            // `prepare` is `FnMut` (one future per replay attempt), so the
            // `async move` block must only take ownership of `Copy` values:
            // re-borrow the request-scoped `res` / `key` here and let each
            // attempt move the `&` (shared references are `Copy`), keeping
            // the owned values available to the caller after the replay.
            let (res, key) = (&res, &key);
            async move {
                if let Err(e) = apply_patch(&mut merged, content_type, patch) {
                    return Err(e.into_response());
                }
                // Third-round review (P2): a patch may not RETYPE the object
                // (a `kind` / `apiVersion` the URL does not serve is a `400`
                // -- the generic PUT/apply rule, which the patch side used to
                // bypass by overwriting the type meta unconditionally).
                if let Err(message) = check_type_meta(&merged, &res.api_version, &res.kind) {
                    return Err(ApiError::BadRequest(message).into_response());
                }
                set_type_meta(&mut merged, &res.api_version, &res.kind);
                // Nor may it leave a non-object `metadata` (JSON-Patch
                // `replace /metadata`), RENAME the object (a merge /
                // JSON-Patch `metadata.name` edit would desync every
                // `ns/name`-keyed informer: upstream `checkName`), or MOVE it
                // to another namespace -- all `400` before any write.
                if let Err(message) = normalize_metadata_shape(&mut merged) {
                    return Err(ApiError::BadRequest(message).into_response());
                }
                if let Err(message) = check_url_name(&merged, name) {
                    return Err(ApiError::BadRequest(message).into_response());
                }
                if let Some(ns) = &loc.namespace {
                    if let Err(message) = reconcile_namespace(&mut merged, ns) {
                        return Err(ApiError::BadRequest(message).into_response());
                    }
                }
                // Second-round review (P1): the server-owned deletion state
                // is guarded on the FINAL merged object against the raw live
                // entry -- a patch may not add / clear / alter a stamp, add a
                // finalizer to a terminating object, persist a malformed
                // finalizer list, or rewrite `metadata.uid`.
                if let Err(violation) =
                    crate::deletion::guard_finalizers(Some(&current.value), &merged)
                {
                    return Err(
                        crate::deletion::finalizer_violation(violation, &res.kind, name)
                            .into_response(),
                    );
                }
                match crate::deletion::guard_timestamp(&current.value, &merged) {
                    Ok(None) => {}
                    Ok(Some(stored_ts)) => {
                        if let Err(message) = crate::deletion::set_stamp(&mut merged, &stored_ts) {
                            return Err(ApiError::BadRequest(message).into_response());
                        }
                    }
                    Err(violation) => {
                        return Err(crate::deletion::timestamp_violation(
                            violation, &res.kind, name,
                        )
                        .into_response())
                    }
                }
                if crate::deletion::uid_mismatch(&current.value, &merged) {
                    return Err(ApiError::Conflict {
                        kind: res.kind.clone(),
                        name: name.to_string(),
                    }
                    .into_response());
                }
                // A patch that dropped / blanked `metadata.uid` (e.g. a
                // JSON-Patch `remove`) keeps the stored identity.
                if let Err(message) = crate::deletion::preserve_uid(&current.value, &mut merged) {
                    return Err(ApiError::BadRequest(message).into_response());
                }
                // Third-round review (P2): the FINAL merged object must carry
                // its identity -- URL name + uid (a legacy stored object
                // without one gets it assigned here). `422`, zero writes.
                crate::state::ensure_object_uid(&mut merged);
                if let Err(message) = require_final_identity(&merged, name) {
                    return Err(ApiError::Invalid {
                        kind: res.kind.clone(),
                        message,
                    }
                    .into_response());
                }
                // Server-owned Orphan marker (Q20): restored from the live
                // object, never dropped by a patch (same rule as PUT/apply).
                if let Err(message) =
                    crate::item_orphan::guard_orphan_marker(Some(&current.value), &mut merged)
                {
                    return Err(ApiError::BadRequest(message).into_response());
                }
                // Server-owned `kubernetes` finalizer on a Namespace: a
                // patch that dropped or emptied the list gets it back (same
                // rule as PUT / create / SSA), so only the namespace
                // controller's drain can complete the delete.
                if res.kind == "Namespace" {
                    crate::collection::ensure_namespace_finalizer(&mut merged);
                }
                if res.kind == "Secret" {
                    if let Err(message) = crate::secret::normalize_secret(&mut merged) {
                        return Err(ApiError::Invalid {
                            kind: res.kind.clone(),
                            message,
                        }
                        .into_response());
                    }
                }
                // S53 (Q64 review P1-①): PATCH runs the same cross-resource
                // admission as create/replace — the FINAL merged object is checked
                // before the CAS write (a patch/apply could previously smuggle an
                // out-of-subset spec past the create-path gate, e.g. SCTP
                // NetworkPolicy ports).
                if let Err(message) = api::validate::admit(&loc.group, &res.kind, &merged) {
                    return Err(ApiError::Invalid {
                        kind: res.kind.clone(),
                        message,
                    }
                    .into_response());
                }
                // S52-D0 (T4.3 Scope C, Q44): Service write-path admission —
                // the FINAL merged object (post-patch) is validated
                // against the stored object BEFORE the CAS write: a set
                // clusterIP/nodePort is immutable (change or drop -> 422),
                // otherwise the create-path judgment (validate-or-allocate) runs.
                if res.kind == "Service" {
                    if let Err(err) = service_ip::validate_on_write(
                        &st.store,
                        key,
                        Some(&current.value),
                        &mut merged,
                        &st.service_cidr,
                    )
                    .await
                    {
                        return Err(service::error_response(err, &res.kind));
                    }
                }
                Ok(merged)
            }
        },
    )
    .await;
    match written {
        Ok(entry) => patch_written(st, &res, &key, name, entry).await,
        // `replay_patch` boxes its error (clippy::result_large_err): the
        // boxed `Response` is the finished wire answer, unbox and return it.
        Err(response) => *response,
    }
}

/// Apply a patch per its Content-Type (pub(crate): the node status
/// subresource reuses the exact same wire semantics):
///  - `application/strategic-merge-patch+json` -> core/v1 strategies
///  - `application/merge-patch+json`           -> RFC 7386 (deep merge)
///  - `application/json-patch+json`            -> RFC 6902
///
/// Unknown content-type falls back to strategic merge (kubectl default).
///
/// **Unified object validation** (review fix): the patched value must stay
/// a JSON object. `strategic_merge` REPLACES the whole target for a
/// top-level scalar/array patch and `{"$patch":"delete"}` nulls it, and
/// `admit` reads the object by pointer -- so a non-object result used to
/// skip every admission rule (SCTP NetworkPolicy ports, Agent sandbox
/// policy, ...) and persist a non-object blob. Both are `400 BadRequest`
/// before any storage write.
pub(crate) fn apply_patch(
    target: &mut Value,
    content_type: &str,
    patch: &[u8],
) -> Result<(), ApiError> {
    if content_type.contains("json-patch") {
        let p: api::patch::JsonPatch =
            serde_json::from_slice(patch).map_err(|e| ApiError::BadRequest(e.to_string()))?;
        api::patch::apply_json_patch(target, &p)
            .map_err(|e| ApiError::BadRequest(e.to_string()))?;
        return require_object(target);
    }
    let patch_value: Value =
        serde_json::from_slice(patch).map_err(|e| ApiError::BadRequest(e.to_string()))?;
    let strategy = if content_type.contains("merge-patch") && !content_type.contains("strategic") {
        api::patch::PatchStrategy::default()
    } else {
        api::patch::PatchStrategy::kubernetes_defaults()
    };
    api::patch::strategic_merge(target, &patch_value, &strategy)
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    require_object(target)
}

/// Shared success projection of a PATCH / PUT write: Service collision
/// self-heal, finalizer-completion sweep, and the fresh `resourceVersion`
/// (projected from the write's `mod_revision`, Q10).
async fn patch_written(
    st: &AppState,
    res: &crate::state::Resolved,
    key: &storage::Key,
    name: &str,
    entry: storage::StoredEntry,
) -> Response {
    let entry = if res.kind == "Service" {
        // The create-path CAS self-heal precedent (collection.rs): a write
        // race that re-took our values is repaired, never failed here.
        let entry = service::heal_nodeport_collision(&st.store, key, entry).await;
        service_ip::heal_clusterip_collision(&st.store, key, entry, &st.service_cidr).await
    } else {
        entry
    };
    // Finalizer completion IS a hard delete (the object left the API): a
    // Node takes its tunnel state with it exactly as on the DELETE route
    // (A8 / Q65) -- but only once the storage delete confirmed it gone.
    if finalize_if_complete(st, key, &entry).await {
        forget_node_tunnel(st, res, name);
    }
    let mut v = entry.value;
    set_resource_version(&mut v, entry.mod_revision);
    (StatusCode::OK, Json(v)).into_response()
}

/// The patched value must remain a JSON object (see [`apply_patch`]).
fn require_object(target: &Value) -> Result<(), ApiError> {
    if target.is_object() {
        Ok(())
    } else {
        Err(ApiError::BadRequest(
            "the patched object must be a JSON object: a patch may not replace the whole \
             object with a non-object value"
                .into(),
        ))
    }
}

// ---------------------------------------------------------------------------
// Finalizer helpers (T3.1b, Q20)
// ---------------------------------------------------------------------------

/// Bounded CAS attempts for the finalizer-completion terminal delete
/// (one initial attempt + retries after a concurrent write).
const MAX_FINALIZE_DELETE_RETRIES: usize = 3;

/// True when `metadata.finalizers` gates a delete. Fail-closed: a non-null
/// value that is not an array (malformed) counts as "finalizers present" so
/// the completion sweep and the plain-delete path can never hard-delete an
/// object whose finalizer the caller believes is set (review fix).
pub(crate) fn has_finalizers(v: &Value) -> bool {
    match v.pointer("/metadata/finalizers") {
        None | Some(serde_json::Value::Null) => false,
        Some(serde_json::Value::Array(a)) => !a.is_empty(),
        Some(_) => true,
    }
}

/// True when the stored body completed a soft delete: a real (non-null)
/// `deletionTimestamp` AND finalizers empty/absent (upstream: the object
/// must be removed). `deletionTimestamp: null` is the zero value and is
/// NOT a stamp (review fix: it used to read as `is_some()` and hard-delete).
fn deletion_finalized(v: &Value) -> bool {
    matches!(
        crate::deletion::stamp_of(v),
        crate::deletion::Stamp::Stamped(_)
    ) && !has_finalizers(v)
}

/// Best-effort terminal delete after a successful PUT/PATCH: an object whose
/// finalizers emptied while a `deletionTimestamp` was set is removed
/// (upstream apiserver behavior). In-process controllers bypass the
/// apiserver (Q19) -- the namespace controller performs its own terminal
/// delete; this rule covers kubectl-driven PUT/PATCH flows.
///
/// The terminal delete is a CAS on the revision of the write that emptied
/// the finalizers -- NEVER `None`: an unconditional delete could remove a
/// NEWER revision a concurrent writer just produced (e.g. it re-added a
/// finalizer, which must keep the object alive). On conflict the object is
/// re-read and re-evaluated (`deletionTimestamp` set + finalizers still
/// empty), then the delete is retried on the fresh revision, bounded.
///
/// Returns `true` ONLY when the object is confirmed gone from storage (the
/// delete removed it, or it was already absent) -- the caller drops Node
/// tunnel state on exactly that outcome (A8 / Q65). An abort, a failed
/// delete or an exhausted budget keeps the object (and its credential).
pub(crate) async fn finalize_if_complete(
    st: &AppState,
    key: &storage::Key,
    entry: &storage::StoredEntry,
) -> bool {
    if !deletion_finalized(&entry.value) {
        return false;
    }
    let mut revision = entry.mod_revision;
    for attempt in 0..=MAX_FINALIZE_DELETE_RETRIES {
        match st.store.delete(key, Some(revision)).await {
            // Removed by this call, or already absent: gone either way.
            Ok(_) => return true,
            Err(e @ storage::StorageError::Conflict { .. }) => {
                if attempt == MAX_FINALIZE_DELETE_RETRIES {
                    tracing::debug!(
                        key = %key.as_path(),
                        error = %e,
                        "finalizer-completion delete retry budget exhausted"
                    );
                    return false;
                }
                // Re-reconcile: a concurrent write may have re-added a
                // finalizer (object must stay) or merely bumped the
                // revision (still finalized -> retry on the fresh RV).
                let current = match st.store.get(key).await {
                    Ok(Some(cur)) => cur,
                    // Vanished under us: the object is gone.
                    Ok(None) => return true,
                    Err(err) => {
                        tracing::debug!(
                            key = %key.as_path(),
                            error = %err,
                            "finalizer-completion re-read failed"
                        );
                        return false;
                    }
                };
                if !deletion_finalized(&current.value) {
                    tracing::debug!(
                        key = %key.as_path(),
                        "finalizer-completion delete aborted: object is no longer finalized"
                    );
                    return false;
                }
                revision = current.mod_revision;
            }
            Err(e) => {
                // A concurrent delete winning the race is fine; anything else is
                // surfaced but must not fail the just-successful write.
                tracing::debug!(key = %key.as_path(), error = %e, "finalizer-completion delete failed");
                return false;
            }
        }
    }
    false
}
