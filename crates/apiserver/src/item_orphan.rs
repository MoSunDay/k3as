//! Orphan propagation marker (TODO **T3.1b**, decision **Q20**) for
//! `DELETE ...?propagationPolicy=Orphan`.
//!
//! The `init-pro.io/deletion-propagation=Orphan` annotation is CAS-written
//! onto the LIVE object first and the hard delete follows on the fresh
//! revision, so the emitted DELETE event -- what the garbage collector
//! reads (`controllers` `gc.rs`, the single consumer) -- carries the
//! marker. The two writes are not atomic: when the hard delete fails the
//! marker is rolled back (CAS, bounded) BEFORE the error is returned, and
//! a plain delete strips any marker a failed rollback left behind, so a
//! later default DELETE can never inherit Orphan propagation ("no sticky
//! marker"). Split out of `item.rs` for the file-size cap; the DELETE
//! dispatch is [`crate::item_delete::do_delete`].
//!
//! **Second-round review (P2)**: every write here is a CAS on the revision
//! of the read that decided the mode (never `None`); the marker write fails
//! closed (a body whose `annotations` cannot hold the marker is a `422`,
//! never a silent no-op followed by a marker-less delete) and the persisted
//! blob is verified (`has_orphan_marker`) after the write. A marker already
//! on the live object is not rewritten (idempotent); a lost CAS after the
//! marker write rolls the marker back and asks the caller to re-decide.

use axum::response::IntoResponse;
use serde_json::Value;

use crate::deletion::merge_annotation;
use crate::error::{storage_error, ApiError};
use crate::item_delete_reply::{gone, ok_gone, DeleteOutcome, DeleteResult};
use crate::state::AppState;

/// The Orphan-propagation marker annotation (Q20). Written by
/// [`orphan_delete`] / the soft-delete stamp and read by the garbage
/// collector off the DELETE event.
pub(crate) const ORPHAN_ANNOTATION: &str = "init-pro.io/deletion-propagation";

/// Bounded CAS attempts to roll a temporary Orphan marker back off the live
/// object after the hard delete failed.
const MAX_MARKER_ROLLBACK_ATTEMPTS: usize = 3;

/// Result of the stale-marker strip write.
pub(crate) enum StripOutcome {
    /// Marker stripped; the following delete must CAS on this fresh entry.
    Stripped(storage::StoredEntry),
    /// Finished without a delete (object gone / write failed): the wire
    /// answer (+ "object confirmed gone").
    Done(DeleteResult),
    /// The strip lost its CAS race: re-read and re-decide the delete mode.
    Retry,
}

/// Orphan delete: write the propagation marker (CAS, honouring the caller's
/// `?resourceVersion=`), then hard delete on the fresh revision so the
/// DELETE event (what the GC consumes) carries it. The two writes are not
/// atomic: when the hard delete fails the marker is still on the LIVE object,
/// so it is rolled back (CAS) before the error is returned -- otherwise a
/// later default DELETE would inherit Orphan propagation. A marker already
/// present is not rewritten. A delete CAS loss (no caller RV) rolls the
/// marker back and asks for a fresh re-decision instead of retrying blind.
pub(crate) async fn orphan_delete(
    st: &AppState,
    res: &crate::state::Resolved,
    key: &storage::Key,
    current: storage::StoredEntry,
    cas_revision: Option<u64>,
    name: &str,
) -> DeleteOutcome {
    let already_marked = has_orphan_marker(&current.value);
    let marked = if already_marked {
        current.clone()
    } else {
        let mut body = current.value.clone();
        // Fail closed: a body that cannot carry the marker must not be
        // hard-deleted as if it were marked (review fix).
        if let Err(message) = merge_annotation(&mut body, ORPHAN_ANNOTATION, "Orphan") {
            return DeleteOutcome::Done((
                ApiError::Invalid {
                    kind: res.kind.clone(),
                    message,
                }
                .into_response(),
                false,
            ));
        }
        let if_revision = Some(cas_revision.unwrap_or(current.mod_revision));
        match st.store.update(key, body, if_revision).await {
            Ok(entry) => entry,
            // Vanished between the read and the write: gone, idempotent 404.
            Err(e @ storage::StorageError::NotFound { .. }) => {
                return DeleteOutcome::Done((
                    storage_error(e, &res.kind, name).into_response(),
                    true,
                ))
            }
            Err(storage::StorageError::Conflict { .. }) => return DeleteOutcome::Retry,
            Err(e) => {
                return DeleteOutcome::Done((
                    storage_error(e, &res.kind, name).into_response(),
                    false,
                ))
            }
        }
    };
    // Post-write verification (fail-closed): a backend that dropped the
    // marker must not be followed by a marker-less hard delete -- roll the
    // write back and fail.
    if !has_orphan_marker(&marked.value) {
        tracing::error!(
            key = %key.as_path(),
            "orphan marker update did not persist the annotation; rolling back"
        );
        if !already_marked {
            let _ = st
                .store
                .update(key, current.value, Some(marked.mod_revision))
                .await;
        }
        return DeleteOutcome::Done((
            ApiError::Internal(
                "the orphan propagation marker could not be persisted; the write was rolled \
                 back, retry the delete"
                    .into(),
            )
            .into_response(),
            false,
        ));
    }
    // The delete is ALWAYS a CAS: the caller's RV (when nothing was written
    // under it), else the fresh revision of the marker write / read.
    let delete_revision = Some(if already_marked {
        cas_revision.unwrap_or(current.mod_revision)
    } else {
        marked.mod_revision
    });
    match st.store.delete(key, delete_revision).await {
        Ok(Some(deleted)) => DeleteOutcome::Done(ok_gone(res, deleted)),
        Ok(None) => DeleteOutcome::Done(gone(res, name)),
        Err(storage::StorageError::Conflict { .. }) => {
            // The marker is on the live object: remove it before the caller
            // re-decides (a concurrent finalizer write turned this into a
            // soft delete that re-marks if -- and only if -- the policy still
            // says Orphan). Only an Orphan-valued marker is touched
            // (single-writer annotation).
            if !rollback_orphan_marker(st, key).await {
                return DeleteOutcome::Done(rollback_failed());
            }
            DeleteOutcome::Retry
        }
        Err(e) => {
            if !rollback_orphan_marker(st, key).await {
                return DeleteOutcome::Done(rollback_failed());
            }
            DeleteOutcome::Done((storage_error(e, &res.kind, name).into_response(), false))
        }
    }
}

/// Guard the server-owned Orphan propagation marker on a client write
/// (PUT replace / PATCH / server-side apply / POST create, Q20).
///
/// The marker is written ONLY by the DELETE route (`?propagationPolicy=
/// Orphan`) and read by the garbage collector off the DELETE event. A
/// client write that drops it from a terminating object would make the
/// later finalizer-completion DELETE event lose its Orphan propagation (the
/// GC would cascade instead of orphaning) -- so a STORED marker is restored
/// into the persisted body (never cleared or rewritten). A client write
/// that INTRODUCES the marker on an object that does not carry it is
/// rejected: it would make a later soft delete + completion event claim
/// Orphan propagation the caller never asked for.
pub(crate) fn guard_orphan_marker(stored: Option<&Value>, body: &mut Value) -> Result<(), String> {
    let Some(stored) = stored else {
        return reject_introduced_marker(body);
    };
    if has_orphan_marker(stored) {
        if has_orphan_marker(body) {
            return Ok(());
        }
        // Restore (a body that cannot hold the marker is malformed metadata).
        return merge_annotation(body, ORPHAN_ANNOTATION, "Orphan");
    }
    reject_introduced_marker(body)
}

/// A client may not introduce the server-managed marker.
fn reject_introduced_marker(body: &Value) -> Result<(), String> {
    if has_orphan_marker(body) {
        return Err(format!(
            "{ORPHAN_ANNOTATION}: Invalid value: \"Orphan\": the annotation is server-managed \
             (the Orphan propagation marker is written by DELETE \
             ?propagationPolicy=Orphan only) and may not be set by clients"
        ));
    }
    Ok(())
}

/// True when the object carries the Orphan propagation marker.
pub(crate) fn has_orphan_marker(v: &Value) -> bool {
    v.pointer("/metadata/annotations")
        .and_then(|a| a.get(ORPHAN_ANNOTATION))
        .and_then(Value::as_str)
        == Some("Orphan")
}

/// Remove one annotation key (and an emptied annotations map).
/// `pub(crate)`: the soft-delete projection (`item_delete_projection`)
/// uses it to strip a stale Orphan marker on a cascade delete (review fix).
pub(crate) fn remove_annotation(v: &mut Value, key: &str) {
    let Some(meta) = v.get_mut("metadata").and_then(Value::as_object_mut) else {
        return;
    };
    let Some(annotations) = meta.get_mut("annotations").and_then(Value::as_object_mut) else {
        return;
    };
    annotations.remove(key);
    if annotations.is_empty() {
        meta.remove("annotations");
    }
}

/// Strip a stale Orphan marker with a CAS write (the request's RV, else the
/// revision just read). Returns the fresh entry so the following delete can
/// CAS on it; a lost race is a [`StripOutcome::Retry`] (the plain delete
/// must re-read, never fall back to an unconditional delete).
pub(crate) async fn strip_marker(
    st: &AppState,
    res: &crate::state::Resolved,
    key: &storage::Key,
    current: storage::StoredEntry,
    cas_revision: Option<u64>,
    name: &str,
) -> StripOutcome {
    let mut body = current.value.clone();
    remove_annotation(&mut body, ORPHAN_ANNOTATION);
    let if_revision = Some(cas_revision.unwrap_or(current.mod_revision));
    match st.store.update(key, body, if_revision).await {
        Ok(entry) => StripOutcome::Stripped(entry),
        Err(e @ storage::StorageError::NotFound { .. }) => {
            StripOutcome::Done((storage_error(e, &res.kind, name).into_response(), true))
        }
        Err(storage::StorageError::Conflict { .. }) => StripOutcome::Retry,
        Err(e) => StripOutcome::Done((storage_error(e, &res.kind, name).into_response(), false)),
    }
}

/// The marker is still on the live object AND the rollback failed: the
/// request must fail loudly (never a success that leaves a sticky marker).
fn rollback_failed() -> DeleteResult {
    (
        ApiError::Internal(
            "orphan delete failed and the propagation marker could not be rolled back; retry \
             the delete"
                .into(),
        )
        .into_response(),
        false,
    )
}

/// Roll the temporary Orphan marker back off the live object (best effort,
/// bounded CAS): re-read, and if the marker is still `Orphan`, remove it on
/// the revision just read. A concurrent writer that already removed or
/// changed the marker ends the loop successfully (nothing left to clean).
pub(crate) async fn rollback_orphan_marker(st: &AppState, key: &storage::Key) -> bool {
    for _ in 0..MAX_MARKER_ROLLBACK_ATTEMPTS {
        let current = match st.store.get(key).await {
            Ok(Some(entry)) => entry,
            // Gone: nothing left to roll back.
            Ok(None) => return true,
            Err(e) => {
                tracing::warn!(key = %key.as_path(), error = %e, "orphan marker rollback read failed");
                return false;
            }
        };
        if !has_orphan_marker(&current.value) {
            return true;
        }
        let mut body = current.value;
        remove_annotation(&mut body, ORPHAN_ANNOTATION);
        match st.store.update(key, body, Some(current.mod_revision)).await {
            Ok(_) => return true,
            // Lost the race: re-read and retry (the marker may be gone).
            Err(storage::StorageError::Conflict { .. }) => continue,
            Err(e) => {
                tracing::warn!(
                    key = %key.as_path(),
                    error = %e,
                    "orphan marker rollback write failed"
                );
                return false;
            }
        }
    }
    tracing::warn!(key = %key.as_path(), "orphan marker rollback budget exhausted");
    false
}
