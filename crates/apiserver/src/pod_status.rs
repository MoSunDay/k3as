//! Pod status subresource (TODO **T4.2**).
//!
//! `PUT /api/v1/namespaces/<ns>/pods/<name>/status` — the upstream status
//! write path the kubelet drives (`pods/status`). By upstream convention the
//! kubelet PUTs the **full Pod**, but only `.status` is writable through this
//! route: the stored object's `metadata`/`spec` are preserved untouched and
//! only the `.status` subtree is replaced.
//!
//! Semantics (upstream parity):
//!  - pod missing -> `404 pods "<name>" not found`
//!  - body without a `.status` field -> `422 Invalid`
//!  - concurrent writer between the read and the CAS -> `409 Conflict`
//!  - a foreign `kind` / `apiVersion`, a different `metadata.name` or a
//!    non-object `metadata` -> `400 BadRequest` before any read (the Node
//!    status request-identity guards, review P3)
//!  - a malformed `metadata.resourceVersion` -> `400 Invalid`; an explicit
//!    RV that is not the live revision -> `409 Conflict`, zero writes.

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::Value;

use crate::apply::ApplyQuery;
use crate::error::{storage_error, ApiError};
use crate::state::{namespaced_key, set_resource_version, AppState};

/// `PUT /api/v1/namespaces/{namespace}/pods/{name}/status`
pub(crate) async fn put_pod_status(
    State(st): State<AppState>,
    Path((namespace, name)): Path<(String, String)>,
    Query(q): Query<ApplyQuery>,
    body: Bytes,
) -> Response {
    // `?dryRun=All` must never be silently ignored: this route has no
    // dry-run projection, so the write is refused with zero side effects.
    if let Some(response) = crate::dry_run::reject(q.dry_run.values()) {
        return response;
    }
    let mut parsed = match serde_json::from_slice::<Value>(&body) {
        Ok(v) => v,
        Err(_) => return ApiError::BadRequest("invalid JSON".into()).into_response(),
    };
    // Same request-identity guards as the Node status routes (review P3):
    // a foreign `kind` / `apiVersion`, a different `metadata.name` or a
    // non-object `metadata` is a `400` BEFORE any read (`metadata: null`
    // is the zero value, removed). The kubelet's status stub carries the
    // matching type meta + name, so it is unaffected.
    if let Err(message) = crate::state::check_type_meta(&parsed, "v1", "Pod") {
        return ApiError::BadRequest(message).into_response();
    }
    if let Err(message) = crate::state::normalize_metadata_shape(&mut parsed) {
        return ApiError::BadRequest(message).into_response();
    }
    if let Err(message) = crate::state::check_url_name(&parsed, &name) {
        return ApiError::BadRequest(message).into_response();
    }
    // Strict RV wire typing: a malformed `metadata.resourceVersion` is a
    // `400 Invalid` before any read; `null` / `""` mean "no precondition".
    let requested_rv = match crate::state::resource_revision(&parsed) {
        Ok(revision) => revision,
        Err(message) => {
            return ApiError::InvalidValue {
                kind: "Pod".into(),
                name: name.clone(),
                message,
            }
            .into_response()
        }
    };

    let key = namespaced_key("", "pods", &namespace, &name);
    let entry = match st.store.get(&key).await {
        Ok(Some(entry)) => entry,
        Ok(None) => {
            return ApiError::NotFound {
                kind: "pods".into(),
                name,
            }
            .into_response()
        }
        Err(e) => return storage_error(e, "pods", &name).into_response(),
    };

    // Only `.status` is writable here; an empty/null status still overwrites
    // (kubelet may clear it), but a body without the field at all is invalid.
    let Some(new_status) = parsed.pointer("/status").cloned() else {
        return ApiError::Invalid {
            kind: "Pod".into(),
            message: "body must carry a .status field".into(),
        }
        .into_response();
    };
    // UID fence (second-round review): `metadata.uid` is immutable -- a
    // status write meant for a previous incarnation (same name, recreated
    // object) must not land on the new one. An absent / empty uid is "no
    // opinion" (the kubelet's status stubs carry none).
    if crate::deletion::uid_mismatch(&entry.value, &parsed) {
        return ApiError::Conflict {
            kind: "Pod".into(),
            name: name.clone(),
        }
        .into_response();
    }

    // CAS on the revision just read (the entry's mod_revision). NOT the
    // embedded metadata.resourceVersion: written values are stored verbatim,
    // so after any client read-modify-write (e.g. the scheduler binding) the
    // embedded RV lags mod_revision and a CAS on it 409s forever (seen live:
    // kubelet status writes looping 409, pods stuck non-Ready, T4.2).
    //
    // A caller that DOES carry an explicit `metadata.resourceVersion` states
    // a precondition (upstream parity, the Node status apply rule): it must
    // be the live revision -- stale -> the exact storage `409`, zero writes.
    // The kubelet's stub carries none, so the T4.2 read-modify-write lesson
    // above is untouched.
    if let Some(expected) = requested_rv {
        if expected != entry.mod_revision {
            return storage_error(
                storage::StorageError::Conflict {
                    key: key.as_path(),
                    expected: Some(expected),
                    have: Some(entry.mod_revision),
                },
                "pods",
                &name,
            )
            .into_response();
        }
    }
    let cas_rev = Some(entry.mod_revision);
    let mut pod = entry.value;
    pod["status"] = new_status;
    match st.store.update(&key, pod, cas_rev).await {
        Ok(mut entry) => {
            set_resource_version(&mut entry.value, entry.mod_revision);
            (StatusCode::OK, Json(entry.value)).into_response()
        }
        Err(e) => storage_error(e, "pods", &name).into_response(),
    }
}
