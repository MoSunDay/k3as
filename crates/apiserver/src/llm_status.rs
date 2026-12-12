//! `init-pro.io/v1` `Llm` status subresource (TODO **03-2**).
//!
//! `PUT|PATCH /apis/init-pro.io/v1/namespaces/{namespace}/llms/{name}/status`
//! — the status write path driven by `scheduler` (binding phase/node) and
//! `kubelet::llms` (allocated GPUs, loaded/resident models, endpoint, metrics,
//! conditions).
//!
//! Mirrors `pod_status.rs` and `node_status.rs`:
//! - Only `.status` is writable through this route — `spec`, `metadata`
//!   (labels/annotations/finalizers/uid) and `typeMeta` survive untouched.
//! - Missing `Llm` -> `404 llms "<name>" not found` (never creates).
//! - PUT / SSA body without `.status` -> `422 Invalid`.
//! - Mismatched `metadata.uid` -> `409 Conflict`.
//! - Stale explicit `metadata.resourceVersion` or concurrent CAS -> `409 Conflict`.
//! - `?dryRun=` -> `400 Unsupported` with zero writes.
#![forbid(unsafe_code)]

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};

use api::apply::{apply_object, set_managed_fields, ApplyOptions};
use api::llm::{
    API_VERSION as LLM_API_VERSION, GROUP as LLM_GROUP, KIND as LLM_KIND, PLURAL as LLM_PLURAL,
    VERSION as LLM_VERSION,
};
use api::patch::PatchStrategy;

use crate::apply::ApplyQuery;
use crate::error::{storage_error, ApiError};
use crate::item;
use crate::patch_conflict::replay_patch;
use crate::state::{namespaced_key, resolve, resource_revision, set_resource_version, AppState};

/// `PUT /apis/init-pro.io/v1/namespaces/{namespace}/llms/{name}/status`
pub(crate) async fn put_llm_status(
    State(st): State<AppState>,
    Path((namespace, name)): Path<(String, String)>,
    Query(q): Query<ApplyQuery>,
    body: Bytes,
) -> Response {
    if let Some(response) = crate::dry_run::reject(q.dry_run.values()) {
        return response;
    }
    let mut parsed = match serde_json::from_slice::<Value>(&body) {
        Ok(v) => v,
        Err(_) => return ApiError::BadRequest("invalid JSON".into()).into_response(),
    };
    if let Err(message) = crate::state::check_type_meta(&parsed, LLM_API_VERSION, LLM_KIND) {
        return ApiError::BadRequest(message).into_response();
    }
    if let Err(message) = crate::state::normalize_metadata_shape(&mut parsed) {
        return ApiError::BadRequest(message).into_response();
    }
    if let Err(message) = crate::state::check_url_name(&parsed, &name) {
        return ApiError::BadRequest(message).into_response();
    }
    let requested_rv = match resource_revision(&parsed) {
        Ok(revision) => revision,
        Err(message) => {
            return ApiError::InvalidValue {
                kind: LLM_PLURAL.into(),
                name: name.clone(),
                message,
            }
            .into_response()
        }
    };

    let key = namespaced_key(LLM_GROUP, LLM_PLURAL, &namespace, &name);
    let entry = match st.store.get(&key).await {
        Ok(Some(entry)) => entry,
        Ok(None) => {
            return ApiError::NotFound {
                kind: LLM_PLURAL.into(),
                name,
            }
            .into_response()
        }
        Err(e) => return storage_error(e, LLM_PLURAL, &name).into_response(),
    };

    let Some(new_status) = parsed.pointer("/status").cloned() else {
        return ApiError::Invalid {
            kind: LLM_KIND.into(),
            message: "body must carry a .status field".into(),
        }
        .into_response();
    };
    if crate::deletion::uid_mismatch(&entry.value, &parsed) {
        return ApiError::Conflict {
            kind: LLM_PLURAL.into(),
            name: name.clone(),
        }
        .into_response();
    }
    if let Some(expected) = requested_rv {
        if expected != entry.mod_revision {
            return storage_error(
                storage::StorageError::Conflict {
                    key: key.as_path(),
                    expected: Some(expected),
                    have: Some(entry.mod_revision),
                },
                LLM_PLURAL,
                &name,
            )
            .into_response();
        }
    }

    let cas_rev = Some(entry.mod_revision);
    let mut llm = entry.value;
    llm["status"] = new_status;
    if let Err(message) = api::validate::admit(LLM_GROUP, LLM_KIND, &llm) {
        return ApiError::Invalid {
            kind: LLM_PLURAL.into(),
            message,
        }
        .into_response();
    }
    match st.store.update(&key, llm, cas_rev).await {
        Ok(mut updated) => {
            set_resource_version(&mut updated.value, updated.mod_revision);
            (StatusCode::OK, Json(updated.value)).into_response()
        }
        Err(e) => storage_error(e, LLM_PLURAL, &name).into_response(),
    }
}

/// `PATCH /apis/init-pro.io/v1/namespaces/{namespace}/llms/{name}/status`
pub(crate) async fn patch_llm_status(
    State(st): State<AppState>,
    Path((namespace, name)): Path<(String, String)>,
    headers: HeaderMap,
    Query(q): Query<ApplyQuery>,
    body: Bytes,
) -> Response {
    if let Some(response) = crate::dry_run::reject(q.dry_run.values()) {
        return response;
    }
    let ct = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/strategic-merge-patch+json");
    if crate::apply::is_apply_ct(ct) {
        let desired = match crate::item_http::parse_apply_body(&body) {
            Ok(v) => v,
            Err(response) => return *response,
        };
        return apply_llm_status(&st, &namespace, &name, desired, &q).await;
    }

    let key = namespaced_key(LLM_GROUP, LLM_PLURAL, &namespace, &name);
    let patch: &[u8] = &body;
    let written = replay_patch(
        &st,
        &key,
        LLM_PLURAL,
        &name,
        ct,
        patch,
        |mut merged, live| async move {
            if let Err(e) = item::apply_patch(&mut merged, ct, patch) {
                return Err(e.into_response());
            }
            // Only `.status` is writable: graft patched status onto the raw
            // stored object so spec/metadata/typeMeta survive byte-for-byte.
            let mut llm = live.value;
            if let Some(new_status) = merged.get("status").cloned() {
                llm["status"] = new_status;
            }
            if let Err(message) = api::validate::admit(LLM_GROUP, LLM_KIND, &llm) {
                return Err(ApiError::Invalid {
                    kind: LLM_PLURAL.into(),
                    message,
                }
                .into_response());
            }
            Ok(llm)
        },
    )
    .await;

    match written {
        Ok(entry) => {
            let mut llm = entry.value;
            set_resource_version(&mut llm, entry.mod_revision);
            (StatusCode::OK, Json(llm)).into_response()
        }
        Err(response) => *response,
    }
}

/// Server-side apply confined strictly to `Llm.status` (never creates, never
/// mutates `spec` or `metadata` except `managedFields` for `subresource=status`).
async fn apply_llm_status(
    st: &AppState,
    namespace: &str,
    name: &str,
    mut desired: Value,
    query: &ApplyQuery,
) -> Response {
    if let Some(response) = crate::dry_run::reject(query.dry_run.values()) {
        return response;
    }
    let bad_request = |message: String| ApiError::BadRequest(message).into_response();
    let Some(res) = resolve(&st.registry, LLM_GROUP, LLM_VERSION, LLM_PLURAL) else {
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
                kind: LLM_PLURAL.into(),
                name: name.to_string(),
                message,
            }
            .into_response()
        }
    };
    let Some(new_status) = desired.get("status").cloned() else {
        return ApiError::Invalid {
            kind: LLM_KIND.into(),
            message: "body must carry a .status field".into(),
        }
        .into_response();
    };

    let key = namespaced_key(LLM_GROUP, LLM_PLURAL, namespace, name);
    let live = match st.store.get(&key).await {
        Ok(Some(entry)) => entry,
        Ok(None) => {
            return ApiError::NotFound {
                kind: LLM_PLURAL.into(),
                name: name.to_string(),
            }
            .into_response()
        }
        Err(e) => return storage_error(e, LLM_PLURAL, name).into_response(),
    };
    if crate::deletion::uid_mismatch(&live.value, &desired) {
        return ApiError::Conflict {
            kind: LLM_PLURAL.into(),
            name: name.to_string(),
        }
        .into_response();
    }
    if let Some(expected) = requested_rv {
        if expected != live.mod_revision {
            return storage_error(
                storage::StorageError::Conflict {
                    key: key.as_path(),
                    expected: Some(expected),
                    have: Some(live.mod_revision),
                },
                LLM_PLURAL,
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
        time: None,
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
            kind: LLM_PLURAL.into(),
            name: name.to_string(),
            conflicts: result
                .conflicts
                .iter()
                .map(|c| (c.path.clone(), c.manager.clone()))
                .collect(),
        }
        .into_response();
    }
    let mut llm = live.value.clone();
    match result.value.get("status") {
        Some(status) => llm["status"] = status.clone(),
        None => {
            if let Some(obj) = llm.as_object_mut() {
                obj.remove("status");
            }
        }
    }
    set_managed_fields(&mut llm, result.managed_fields);
    if let Err(message) = api::validate::admit(LLM_GROUP, LLM_KIND, &llm) {
        return ApiError::Invalid {
            kind: LLM_PLURAL.into(),
            message,
        }
        .into_response();
    }
    match st.store.update(&key, llm, Some(live.mod_revision)).await {
        Ok(mut entry) => {
            set_resource_version(&mut entry.value, entry.mod_revision);
            (StatusCode::OK, Json(entry.value)).into_response()
        }
        Err(e) => storage_error(e, LLM_PLURAL, name).into_response(),
    }
}
