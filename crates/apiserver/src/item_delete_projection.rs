//! DELETE body projection (TODO **T3.1b**, decision **Q20**; third-round
//! review P2/P3): the PURE soft-delete stamp / Orphan-marker projection
//! ([`soft_delete_projection`]) shared by the real soft-delete write
//! (`crate::item_delete::soft_delete`) and the `?dryRun=All` reply
//! ([`dry_run_response`]), plus that reply itself. Split out of
//! `item_delete.rs` for the file-size cap (the `item_delete_reply.rs`
//! precedent): the fresh-read retry loop and the mode writers (soft /
//! Orphan / plain) stay in [`crate::item_delete`]; the request-parameter
//! parsing and the wire reply vocabulary ([`DeleteOutcome`] included) live
//! in [`crate::item_delete_reply`].
//!
//! Zero writes: the projection only clones the body it was handed -- the
//! `?dryRun=All` reply never touches storage or the Node tunnel state.

use axum::response::Response;
use serde_json::Value;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::deletion::{merge_annotation, set_stamp, stamp_of, Stamp};
use crate::item::has_finalizers;
use crate::item_delete_reply::{unrepresentable, OkDeleted};
use crate::item_orphan::{has_orphan_marker, ORPHAN_ANNOTATION};

/// `?dryRun=All`: the body a real DELETE would answer (soft-delete stamp /
/// Orphan marker projected, fresh RV + type meta), with ZERO writes and no
/// tunnel-state change.
///
/// Third-round review: the projection mirrors the real modes' decisions
/// (finalizer-gated -> soft stamp (+ marker); finalizer-less + Orphan ->
/// marker; otherwise unchanged) AND their fail-closed validation -- a body
/// whose `metadata` / `annotations` cannot hold the stamp or the marker
/// answers the SAME `422 Invalid` the real delete would (the pre-fix
/// projection discarded the error and answered a `200` the real delete can
/// never produce), and an already-stamped object is returned unchanged
/// exactly like `crate::item_delete::soft_delete`.
pub(crate) fn dry_run_response(
    res: &crate::state::Resolved,
    current: &storage::StoredEntry,
    orphan: bool,
) -> Response {
    let projected: Result<Value, String> = if has_finalizers(&current.value) {
        soft_delete_projection(&current.value, orphan)
            .map(|projected| projected.unwrap_or_else(|| current.value.clone()))
    } else if orphan && !has_orphan_marker(&current.value) {
        let mut body = current.value.clone();
        merge_annotation(&mut body, ORPHAN_ANNOTATION, "Orphan").map(|()| body)
    } else {
        Ok(current.value.clone())
    };
    match projected {
        Ok(value) => OkDeleted {
            value,
            mod_revision: current.mod_revision,
            api_version: &res.api_version,
            kind: &res.kind,
        }
        .response(),
        Err(message) => unrepresentable(res, message).0,
    }
}

/// The soft-delete body shared by the real write
/// ([`crate::item_delete::soft_delete`]) and the `?dryRun=All` projection
/// ([`dry_run_response`]), so the two can never disagree on what a
/// finalizer-gated DELETE answers: `Ok(None)` = nothing to write (already
/// stamped, marker already present when requested); otherwise the stamped /
/// marked body. Fails closed (`Err`) when the body cannot hold the stamp or
/// the marker.
pub(crate) fn soft_delete_projection(
    current: &Value,
    orphan: bool,
) -> Result<Option<Value>, String> {
    let stamped = matches!(stamp_of(current), Stamp::Stamped(_));
    let marked = has_orphan_marker(current);
    if stamped && (!orphan || marked) {
        return Ok(None);
    }
    let mut body = current.clone();
    if !stamped {
        set_stamp(&mut body, &deletion_now())?;
    }
    if orphan && !marked {
        merge_annotation(&mut body, ORPHAN_ANNOTATION, "Orphan")?;
    }
    Ok(Some(body))
}

// ---------------------------------------------------------------------------
// Soft-delete stamp helpers (T3.1b, Q20)
// ---------------------------------------------------------------------------

/// Current wall clock in RFC3339 (`common::time`, shared with controllers).
fn deletion_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    common::time::now_rfc3339(secs)
}
