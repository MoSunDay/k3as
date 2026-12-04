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
use crate::item_orphan::{has_orphan_marker, remove_annotation, ORPHAN_ANNOTATION};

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
/// stamped AND the marker already matches the request); otherwise the
/// stamped / marked body. Fails closed (`Err`) when the body cannot hold
/// the stamp or the marker.
///
/// Review fix (stale marker): a CASCADE soft delete of an object that still
/// carries the Orphan marker (left by an earlier `?propagationPolicy=Orphan`
/// attempt whose hard delete failed and rolled back, or by a client
/// re-requesting cascade on an already-marked terminating object) now
/// STRIPS the marker in the same CAS write. Before, `marked` was ignored
/// unless Orphan was requested, so the marker survived into the finalizer
/// completion's terminal DELETE event and the GC orphaned dependents the
/// caller had asked to cascade.
pub(crate) fn soft_delete_projection(
    current: &Value,
    orphan: bool,
) -> Result<Option<Value>, String> {
    let stamped = matches!(stamp_of(current), Stamp::Stamped(_));
    let marked = has_orphan_marker(current);
    let unmark = !orphan && marked;
    if stamped && marked == orphan {
        return Ok(None);
    }
    let mut body = current.clone();
    if !stamped {
        set_stamp(&mut body, &deletion_now())?;
    }
    if orphan && !marked {
        merge_annotation(&mut body, ORPHAN_ANNOTATION, "Orphan")?;
    }
    if unmark {
        remove_annotation(&mut body, ORPHAN_ANNOTATION);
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A live, finalizer-gated object carrying the given annotations.
    fn gated(annotations: Value) -> Value {
        json!({
            "apiVersion": "v1", "kind": "ConfigMap",
            "metadata": {"name": "c", "namespace": "default",
                         "finalizers": ["example.com/hold"],
                         "annotations": annotations},
            "data": {"k": "v"}
        })
    }

    fn keep_annotation(v: &Value) -> Option<&Value> {
        v.pointer("/metadata/annotations/example.com~1keep")
    }

    /// Review fix (stale marker): a CASCADE soft delete of an object that
    /// still carries the Orphan marker strips it in the SAME write -- the
    /// stamp lands, every other annotation survives, and a repeat is a no-op.
    #[test]
    fn cascade_soft_delete_strips_a_stale_orphan_marker() {
        let current = gated(json!({"example.com/keep": "1", ORPHAN_ANNOTATION: "Orphan"}));
        let out = soft_delete_projection(&current, false).unwrap().unwrap();
        assert!(matches!(stamp_of(&out), Stamp::Stamped(_)), "stamped");
        assert!(!has_orphan_marker(&out), "the stale marker must be gone");
        assert_eq!(
            keep_annotation(&out),
            Some(&json!("1")),
            "other annotations stay"
        );
        assert_eq!(out["metadata"]["finalizers"], json!(["example.com/hold"]));
        assert_eq!(out["data"]["k"], "v");
        // Idempotent: the already-stamped, now-unmarked object needs no
        // second write.
        assert!(soft_delete_projection(&out, false).unwrap().is_none());
        // An Orphan request on the stripped object re-marks it (back-fill).
        let marked = soft_delete_projection(&out, true).unwrap().unwrap();
        assert!(has_orphan_marker(&marked));
        assert_eq!(keep_annotation(&marked), Some(&json!("1")));
    }

    /// The Orphan request keeps its contract (mark when missing, idempotent
    /// once present) and a cascade on an UNmarked object never adds one.
    #[test]
    fn orphan_request_still_marks_and_is_idempotent() {
        let live = gated(json!({"example.com/keep": "1"}));
        let out = soft_delete_projection(&live, true).unwrap().unwrap();
        assert!(has_orphan_marker(&out));
        assert!(matches!(stamp_of(&out), Stamp::Stamped(_)));
        assert_eq!(keep_annotation(&out), Some(&json!("1")));
        // Already stamped + marked + Orphan requested: nothing to write.
        assert!(soft_delete_projection(&out, true).unwrap().is_none());
        let cascade = soft_delete_projection(&live, false).unwrap().unwrap();
        assert!(!has_orphan_marker(&cascade));
        assert!(soft_delete_projection(&cascade, false).unwrap().is_none());
    }

    /// An already-stamped object is rewritten ONLY when the marker
    /// disagrees with the request; the stamp itself is left untouched, and
    /// an emptied annotations map is removed rather than left as `{}`.
    #[test]
    fn stamped_object_is_rewritten_only_when_the_marker_disagrees() {
        let mut stamped = gated(json!({ORPHAN_ANNOTATION: "Orphan"}));
        stamped["metadata"]["deletionTimestamp"] = json!("2026-01-01T00:00:00Z");
        // Orphan: the marker matches -> no write.
        assert!(soft_delete_projection(&stamped, true).unwrap().is_none());
        // Cascade: disagrees -> one write that strips the marker.
        let out = soft_delete_projection(&stamped, false).unwrap().unwrap();
        assert_eq!(
            out["metadata"]["deletionTimestamp"],
            json!("2026-01-01T00:00:00Z"),
            "the stored stamp is preserved"
        );
        assert!(
            out.pointer("/metadata/annotations").is_none(),
            "the emptied annotations map is removed"
        );
        assert!(!has_orphan_marker(&out));
        assert_eq!(keep_annotation(&stamped), None);
    }
}
