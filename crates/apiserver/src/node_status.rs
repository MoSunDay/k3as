//! Node status subresource (workstream A; upstream `nodes/status`).
//!
//! `PUT|PATCH /api/v1/nodes/<name>/status` — the status write path a
//! kubelet-equivalent drives for heartbeats/capacity. Cluster-scoped: no
//! namespace segment. Only the `.status` subtree is writable through this
//! route — `metadata`/`spec` are preserved untouched (same contract as the
//! pod status route, T4.2).
//!
//! Semantics (upstream parity):
//!  - node missing -> `404 nodes "<name>" not found`
//!  - PUT body without a `.status` field -> `422 Invalid`
//!  - concurrent writer between the read and the CAS -> `409 Conflict`;
//!  - PUT with an explicit `metadata.resourceVersion` (review fix, the
//!    `put_pod_status` rule): the value must be the live revision -- stale
//!    -> the exact storage `409 Conflict`, zero writes; a malformed value
//!    -> `400 Invalid` before any read; `null` / `""` / absent -> no
//!    precondition (the write stays a CAS on the revision just read).
//!
//! PATCH honours the standard content types (strategic-merge default,
//! RFC 7386 merge, RFC 6902 json-patch; server-side-apply CTs ride the
//! dedicated `.status`-only apply, [`apply_node_status`] -- never the
//! main-resource apply path) and writes back only the patched `.status`.
//!
//! **T1.2c parity**: a non-apply PATCH rides the exact same
//! optimistic-concurrency state machine as the main-resource
//! [`crate::item::do_patch`] ([`crate::patch_conflict::replay_patch`]), so
//! the status route can no longer answer a merge-patch race with the very
//! first `409`:
//!  - no caller `metadata.resourceVersion` precondition -> a CAS conflict is
//!    replayed on a freshly read object (re-GET every round), bounded by
//!    [`crate::patch_conflict::MAX_PATCH_CONFLICT_RETRIES`]; an exhausted
//!    budget surfaces the original `409`;
//!  - an explicit merge/strategic `metadata.resourceVersion` precondition ->
//!    one attempt only (a stale RV is an immediate `409`, zero successful
//!    writes) and the caller's RV is the storage CAS revision;
//!  - a JSON-Patch `test /metadata/resourceVersion` is checked against the
//!    GET-projected live `mod_revision` (never the raw blob's stripped or
//!    stale embedded RV): fresh -> the patch proceeds, stale -> `409` with
//!    zero writes;
//!  - a non-string / malformed RV is `400 Invalid` before any read/write
//!    (`ApiError::InvalidValue`, the generic mapping);
//!  - the node disappearing mid-replay -> `404 NotFound` (never a conflict);
//!  - the wire-only RV is stripped before the raw storage write (Q10), and
//!    the response carries the stored object with the fresh RV projected.
//!
//! Only `.status` may change through this route: the stored `metadata` /
//! `spec` / typeMeta are persisted verbatim and any attempted edit to them
//! is dropped (an RV precondition carried in `metadata` is still honoured).
//! Admission runs on the final to-be-persisted object, as on the generic
//! PATCH path (a no-op for `Node` today, kept for uniformity).

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};

use api::apply::{apply_object, set_managed_fields, ApplyOptions};
use api::patch::PatchStrategy;

use crate::apply::ApplyQuery;
use crate::error::{storage_error, ApiError};
use crate::item;
use crate::patch_conflict::replay_patch;
use crate::state::{cluster_key, resolve, resource_revision, set_resource_version, AppState};

/// `kind` used in this subresource's `Status` error bodies: the plural
/// resource, matching the existing `nodes "<name>" not found` wire shape
/// (upstream reports the resource, not the kind, for `nodes/status`).
const NODE_STATUS_KIND: &str = "nodes";

/// `PUT /api/v1/nodes/{name}/status`
pub(crate) async fn put_node_status(
    State(st): State<AppState>,
    Path(name): Path<String>,
    Query(q): Query<ApplyQuery>,
    body: Bytes,
) -> Response {
    // `?dryRun=All` must never be silently ignored: this route has no
    // dry-run projection, so the write is refused with zero side effects.
    if let Some(response) = crate::dry_run::reject(q.dry_run.values()) {
        return response;
    }
    let parsed = match serde_json::from_slice::<Value>(&body) {
        Ok(v) => v,
        Err(_) => return ApiError::BadRequest("invalid JSON".into()).into_response(),
    };
    // Strict RV wire typing (the `put_pod_status` rule): a malformed
    // `metadata.resourceVersion` is a `400 Invalid` BEFORE any read;
    // `null` / `""` mean "no precondition".
    let requested_rv = match resource_revision(&parsed) {
        Ok(revision) => revision,
        Err(message) => {
            return ApiError::InvalidValue {
                kind: NODE_STATUS_KIND.into(),
                name: name.clone(),
                message,
            }
            .into_response()
        }
    };

    let key = cluster_key("", "nodes", &name);
    let entry = match st.store.get(&key).await {
        Ok(Some(entry)) => entry,
        Ok(None) => {
            return ApiError::NotFound {
                kind: NODE_STATUS_KIND.into(),
                name,
            }
            .into_response()
        }
        Err(e) => return storage_error(e, NODE_STATUS_KIND, &name).into_response(),
    };

    // Only `.status` is writable here; an empty/null status still overwrites
    // (a kubelet may clear it), but a body without the field at all is
    // invalid — same rule as `put_pod_status`.
    let Some(new_status) = parsed.pointer("/status").cloned() else {
        return ApiError::Invalid {
            kind: "Node".into(),
            message: "body must carry a .status field".into(),
        }
        .into_response();
    };
    // UID fence (second-round review): `metadata.uid` is immutable -- a
    // status write meant for a previous incarnation (same name, re-registered
    // node) must not land on the new one. An absent / empty uid is "no
    // opinion" (status stubs carry none).
    if crate::deletion::uid_mismatch(&entry.value, &parsed) {
        return ApiError::Conflict {
            kind: NODE_STATUS_KIND.into(),
            name: name.clone(),
        }
        .into_response();
    }

    // CAS on the revision just read, NOT the embedded resourceVersion:
    // written values are stored verbatim, so a stale embedded RV would 409
    // forever after any client read-modify-write (T1.2 lesson).
    //
    // Review fix: a caller that DOES carry an explicit
    // `metadata.resourceVersion` states a precondition (the `put_pod_status`
    // rule, upstream status-write parity) -- it must be the live revision,
    // stale -> the exact storage `409 Conflict`, zero writes. Before, the
    // value was silently ignored and a stale status write landed on top of
    // a newer one. A body WITHOUT an RV (the in-tree flannel keeper's
    // status stubs) is unchanged: CAS on the revision just read.
    if let Some(expected) = requested_rv {
        if expected != entry.mod_revision {
            return storage_error(
                storage::StorageError::Conflict {
                    key: key.as_path(),
                    expected: Some(expected),
                    have: Some(entry.mod_revision),
                },
                NODE_STATUS_KIND,
                &name,
            )
            .into_response();
        }
    }
    let cas_rev = Some(entry.mod_revision);
    let mut node = entry.value;
    node["status"] = new_status;
    match st.store.update(&key, node, cas_rev).await {
        Ok(mut entry) => {
            set_resource_version(&mut entry.value, entry.mod_revision);
            (StatusCode::OK, Json(entry.value)).into_response()
        }
        Err(e) => storage_error(e, NODE_STATUS_KIND, &name).into_response(),
    }
}

/// `PATCH /api/v1/nodes/{name}/status`
///
/// The patch is applied to the live object, but only the resulting
/// `.status` is persisted — spec/metadata edits through this route are
/// dropped (upstream status-writability parity). Conflict / precondition
/// semantics are the generic PATCH ones (see the module doc): the replay
/// loop, RV projection and JSON-Patch RV `test` precheck live in
/// [`replay_patch`]; this handler only decides what gets persisted.
pub(crate) async fn patch_node_status(
    State(st): State<AppState>,
    Path(name): Path<String>,
    headers: HeaderMap,
    Query(q): Query<ApplyQuery>,
    body: Bytes,
) -> Response {
    // `?dryRun=All` must never be silently ignored: neither the replay loop
    // nor the apply dispatch below may perform the real write.
    if let Some(response) = crate::dry_run::reject(q.dry_run.values()) {
        return response;
    }
    // Mirror `core_patch`'s dispatch: server-side apply keeps its own
    // field-manager conflict semantics (Q56/Q10 -- never replayed), but
    // confined to `.status` by `apply_node_status` (third-round review: it
    // used to ride the main-resource apply, which could write spec/metadata
    // and create-on-missing).
    let ct = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/strategic-merge-patch+json");
    if crate::apply::is_apply_ct(ct) {
        let desired = match crate::item_http::parse_apply_body(&body) {
            Ok(v) => v,
            Err(response) => return *response,
        };
        return apply_node_status(&st, &name, desired, &q).await;
    }

    let key = cluster_key("", "nodes", &name);
    let patch: &[u8] = &body;
    let written = replay_patch(
        &st,
        &key,
        NODE_STATUS_KIND,
        &name,
        ct,
        patch,
        |mut merged, live| {
            async move {
                // Patch the projected live object (GET RV already set by the
                // replay loop, so a JSON-Patch `test` saw the live revision).
                if let Err(e) = item::apply_patch(&mut merged, ct, patch) {
                    return Err(e.into_response());
                }
                // Only `.status` is writable: graft the patched status subtree
                // onto the RAW stored object, so `metadata` / `spec` / typeMeta
                // survive byte-for-byte and every attempted edit to them is
                // dropped. A patch that removes `.status` leaves the stored
                // status untouched (existing contract).
                let mut node = live.value;
                if let Some(new_status) = merged.get("status").cloned() {
                    node["status"] = new_status;
                }
                // Admission on the FINAL to-be-persisted object (same gate the
                // generic PATCH path runs before its CAS write).
                if let Err(message) = api::validate::admit("", "Node", &node) {
                    return Err(ApiError::Invalid {
                        kind: NODE_STATUS_KIND.into(),
                        message,
                    }
                    .into_response());
                }
                Ok(node)
            }
        },
    )
    .await;
    match written {
        Ok(entry) => {
            let mut node = entry.value;
            set_resource_version(&mut node, entry.mod_revision);
            (StatusCode::OK, Json(node)).into_response()
        }
        // `replay_patch` boxes its error (clippy::result_large_err): the
        // boxed `Response` is the finished wire answer, unbox and return it.
        Err(response) => *response,
    }
}

/// `PATCH /api/v1/nodes/{name}/status` with an apply Content-Type
/// (`application/apply-patch+yaml`): server-side apply confined to the
/// `.status` subresource (third-round review P1).
///
/// The pre-fix dispatch rode the main-resource `apply::do_apply`, so a
/// `nodes/status` apply could rewrite `spec` / `metadata` (smuggling a
/// name, labels or a deletion stamp past the status writability contract)
/// and CREATE the Node when it was absent. This handler keeps the SSA
/// field-manager semantics (`api::apply::apply_object`: ownership,
/// conflicts -> `409`, `force`, ownership prune) but only over the
/// `.status` subtree of an EXISTING Node:
///
///  - the body is checked against the request before anything else (a
///    foreign `kind`/`apiVersion`, a different `metadata.name` or a
///    non-object `metadata` is a `400`; `metadata.resourceVersion` is
///    strictly typed, `400`);
///  - node missing -> `404 nodes "<name>" not found`, ZERO writes (never a
///    create); an explicit RV that is not the live revision -> the exact
///    storage `409`, zero writes; a `metadata.uid` for another incarnation
///    -> `409`;
///  - a body without a `.status` field -> `422 Invalid` (the route's PUT
///    contract; upstream would read it as "drop my status ownership" --
///    a recorded Q59 supported-subset narrowing);
///  - the applied config is `{"status": <body.status>}` merged against the
///    live object; conflicts with another manager -> `409`; the merged
///    `.status` alone is grafted onto the RAW stored object (`metadata` /
///    `spec` / typeMeta survive byte-for-byte), the manager's ownership
///    entry is recorded in `metadata.managedFields` and the FINAL object
///    passes `api::validate::admit` before a CAS on the live revision;
///  - the answer is `200` with the stored object and the fresh RV projected.
///
/// Ownership carries `subresource: "status"` (the upstream
/// `(manager, operation, subresource)` identity in `api::apply`), so the
/// same manager's main-resource entry survives a main -> status -> main run.
async fn apply_node_status(
    st: &AppState,
    name: &str,
    mut desired: Value,
    query: &ApplyQuery,
) -> Response {
    // `?dryRun=All` must never be silently ignored (the caller already
    // rejected it; kept for a direct caller of this function).
    if let Some(response) = crate::dry_run::reject(query.dry_run.values()) {
        return response;
    }
    let bad_request = |message: String| ApiError::BadRequest(message).into_response();
    let Some(res) = resolve(&st.registry, "", "v1", "nodes") else {
        return ApiError::NotFoundResource.into_response();
    };
    if let Err(message) = crate::state::check_type_meta(&desired, &res.api_version, &res.kind) {
        return bad_request(message);
    }
    if let Err(message) = crate::state::normalize_metadata_shape(&mut desired) {
        return bad_request(message);
    }
    if let Err(message) = crate::state::check_url_name(&desired, name) {
        return bad_request(message);
    }
    let requested_rv = match resource_revision(&desired) {
        Ok(revision) => revision,
        Err(message) => {
            return ApiError::InvalidValue {
                kind: NODE_STATUS_KIND.into(),
                name: name.to_string(),
                message,
            }
            .into_response()
        }
    };
    let Some(new_status) = desired.get("status").cloned() else {
        return ApiError::Invalid {
            kind: "Node".into(),
            message: "body must carry a .status field".into(),
        }
        .into_response();
    };

    // Read live object: the status subresource never creates.
    let key = cluster_key("", "nodes", name);
    let live = match st.store.get(&key).await {
        Ok(Some(entry)) => entry,
        Ok(None) => {
            return ApiError::NotFound {
                kind: NODE_STATUS_KIND.into(),
                name: name.to_string(),
            }
            .into_response()
        }
        Err(e) => return storage_error(e, NODE_STATUS_KIND, name).into_response(),
    };
    // UID fence: a status apply meant for a previous incarnation (same
    // name, re-registered node) must not land on the new one.
    if crate::deletion::uid_mismatch(&live.value, &desired) {
        return ApiError::Conflict {
            kind: NODE_STATUS_KIND.into(),
            name: name.to_string(),
        }
        .into_response();
    }
    // An explicit RV precondition must be the live revision (stale -> the
    // exact storage `409`, zero writes); it is then the CAS revision.
    if let Some(expected) = requested_rv {
        if expected != live.mod_revision {
            return storage_error(
                storage::StorageError::Conflict {
                    key: key.as_path(),
                    expected: Some(expected),
                    have: Some(live.mod_revision),
                },
                NODE_STATUS_KIND,
                name,
            )
            .into_response();
        }
    }

    let opts = ApplyOptions {
        field_manager: query
            .field_manager
            .clone()
            .unwrap_or_else(|| "init-pro".to_string()),
        force: query.force.unwrap_or(false),
        api_version: res.api_version.clone(),
        time: None, // RFC-3339 timestamp deferred
        // Ownership/conflicts/prune are keyed on the `status` subresource.
        subresource: Some("status".to_string()),
    };
    let result = apply_object(
        Some(&live.value),
        &json!({ "status": new_status }),
        &opts,
        &PatchStrategy::kubernetes_defaults(),
    );
    if !result.conflicts.is_empty() {
        return ApiError::ApplyConflict {
            kind: NODE_STATUS_KIND.into(),
            name: name.to_string(),
            conflicts: result
                .conflicts
                .iter()
                .map(|c| (c.path.clone(), c.manager.clone()))
                .collect(),
        }
        .into_response();
    }
    // Only `.status` is writable: graft the merged status subtree onto the
    // RAW stored object so `metadata` / `spec` / typeMeta survive
    // byte-for-byte (a `status: null` apply clears it, as the PUT route
    // does), then record the manager's ownership.
    let mut node = live.value.clone();
    match result.value.get("status") {
        Some(status) => node["status"] = status.clone(),
        None => {
            if let Some(obj) = node.as_object_mut() {
                obj.remove("status");
            }
        }
    }
    set_managed_fields(&mut node, result.managed_fields);
    // Admission on the FINAL to-be-persisted object (same gate as the
    // non-apply PATCH path here; a no-op for `Node` today, kept uniform).
    if let Err(message) = api::validate::admit("", "Node", &node) {
        return ApiError::Invalid {
            kind: NODE_STATUS_KIND.into(),
            message,
        }
        .into_response();
    }
    // CAS on the revision just read (a concurrent writer -> the storage
    // `409`; a vanished node -> `404`), never an unconditional write.
    match st.store.update(&key, node, Some(live.mod_revision)).await {
        Ok(mut entry) => {
            set_resource_version(&mut entry.value, entry.mod_revision);
            (StatusCode::OK, Json(entry.value)).into_response()
        }
        Err(e) => storage_error(e, NODE_STATUS_KIND, name).into_response(),
    }
}
