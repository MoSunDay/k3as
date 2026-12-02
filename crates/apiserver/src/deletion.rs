//! Deletion-integrity guards shared by every client write path
//! (second-round APIServer review, T1.2/T3.1b/Q20).
//!
//! `metadata.deletionTimestamp` and `metadata.finalizers` are the
//! server-owned termination state. A client write (POST / PUT / PATCH / server-side apply) may not:
//!   - **add** a stamp to an object that is not terminating (a client could
//!     otherwise trigger the finalizer-completion hard delete, or make a
//!     later DELETE a silent no-op);
//!   - **clear or alter** the stamp of a terminating object (resurrection /
//!     finalizer bypass). An omitted or `null` stamp means "no opinion": the
//!     stored stamp is restored into the value that gets persisted;
//!   - add **new finalizers** to a terminating object;
//!   - persist a malformed `metadata.finalizers` value (`has_finalizers`
//!     would otherwise read it as "no finalizers" and hard-delete).
//!
//! `deletionTimestamp: null` is treated as *unstamped* everywhere (the
//! `metadata.deletionTimestamp` JSON zero value): it can neither complete a
//! soft delete nor make a DELETE idempotently succeed without stamping.
//!
//! Pure functions over JSON values -- no I/O -- so the main-resource write
//! paths, server-side apply and the status subresources share one rule set.

use serde_json::Value;

use crate::error::ApiError;

/// The deletion stamp state of an object body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Stamp {
    /// Absent, JSON `null`, or the empty string (the zero `Time`).
    Unstamped,
    /// A non-empty timestamp (or a malformed non-null value, which counts as
    /// "a stamp is present" so the fail-closed paths never overwrite it).
    Stamped(String),
}

/// Read `metadata.deletionTimestamp` as a [`Stamp`].
pub(crate) fn stamp_of(value: &Value) -> Stamp {
    match value.pointer("/metadata/deletionTimestamp") {
        None | Some(Value::Null) => Stamp::Unstamped,
        Some(Value::String(s)) if s.is_empty() => Stamp::Unstamped,
        Some(Value::String(s)) => Stamp::Stamped(s.clone()),
        Some(other) => Stamp::Stamped(other.to_string()),
    }
}

/// What a client write tried to do to the server-owned stamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TimestampViolation {
    /// A non-null timestamp on an object that is not terminating.
    Added,
    /// A different non-null timestamp on a terminating object.
    Changed,
}

/// Guard the stamp of `incoming` against `stored`.
///
/// `Ok(None)` = write `incoming` unchanged; `Ok(Some(stored_ts))` = the
/// caller must restore the stored stamp into `incoming` before persisting
/// (omitted / `null` stamp on a terminating object); `Err` = an illegal
/// client change (map with [`timestamp_violation`]).
pub(crate) fn guard_timestamp(
    stored: &Value,
    incoming: &Value,
) -> Result<Option<String>, TimestampViolation> {
    match (stamp_of(stored), stamp_of(incoming)) {
        (Stamp::Unstamped, Stamp::Unstamped) => Ok(None),
        (Stamp::Unstamped, Stamp::Stamped(_)) => Err(TimestampViolation::Added),
        (Stamp::Stamped(old), Stamp::Stamped(new)) => {
            if old == new {
                Ok(None)
            } else {
                Err(TimestampViolation::Changed)
            }
        }
        (Stamp::Stamped(old), Stamp::Unstamped) => Ok(Some(old)),
    }
}

/// Map a stamp violation to its wire error (review contract: `400` for a
/// client-added stamp, `409` for a change to a terminating object).
pub(crate) fn timestamp_violation(
    violation: TimestampViolation,
    kind: &str,
    name: &str,
) -> ApiError {
    match violation {
        TimestampViolation::Added => ApiError::BadRequest(
            "metadata.deletionTimestamp: Invalid value: the field is server-managed and may \
             not be set by clients; use DELETE"
                .into(),
        ),
        TimestampViolation::Changed => ApiError::Conflict {
            kind: kind.to_string(),
            name: name.to_string(),
        },
    }
}

/// A finalizer-shape / terminating-object violation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FinalizerViolation {
    /// `metadata.finalizers` is present, non-null and not an array of
    /// strings. `has_finalizers` would read it as "none", so the object
    /// could be hard-deleted despite a finalizer the caller believes is set.
    Malformed,
    /// A terminating object may not gain a finalizer it did not already have.
    AddedWhileDeleting,
}

/// Validate `metadata.finalizers` on `incoming` (shape) and, when `stored`
/// is a terminating object, reject any newly added finalizer.
pub(crate) fn guard_finalizers(
    stored: Option<&Value>,
    incoming: &Value,
) -> Result<(), FinalizerViolation> {
    let incoming_list = match incoming.pointer("/metadata/finalizers") {
        None | Some(Value::Null) => return Ok(()),
        Some(Value::Array(items)) => {
            if items.iter().any(|item| !item.is_string()) {
                return Err(FinalizerViolation::Malformed);
            }
            items
        }
        Some(_) => return Err(FinalizerViolation::Malformed),
    };
    let Some(stored) = stored else {
        return Ok(());
    };
    if stamp_of(stored) == Stamp::Unstamped {
        return Ok(());
    }
    let old = stored
        .pointer("/metadata/finalizers")
        .and_then(Value::as_array);
    if incoming_list
        .iter()
        .any(|item| !old.is_some_and(|list| list.contains(item)))
    {
        return Err(FinalizerViolation::AddedWhileDeleting);
    }
    Ok(())
}

/// Map a finalizer violation to its wire error (`400` for a malformed
/// value, `409` for a finalizer added to a terminating object).
pub(crate) fn finalizer_violation(
    violation: FinalizerViolation,
    kind: &str,
    name: &str,
) -> ApiError {
    match violation {
        FinalizerViolation::Malformed => ApiError::BadRequest(
            "metadata.finalizers: Invalid value: must be an array of strings".into(),
        ),
        FinalizerViolation::AddedWhileDeleting => ApiError::Conflict {
            kind: kind.to_string(),
            name: name.to_string(),
        },
    }
}

/// Drop a `null` / empty-string stamp (the JSON zero value) so it is never
/// persisted as a "stamp" the raw blob could misread later.
pub(crate) fn normalize_null_timestamp(value: &mut Value) {
    if stamp_of(value) == Stamp::Unstamped {
        if let Some(meta) = value.get_mut("metadata").and_then(Value::as_object_mut) {
            meta.remove("deletionTimestamp");
        }
    }
}

/// Insert/replace `metadata.deletionTimestamp`. Fails closed when the body
/// or its `metadata` is not a JSON object: the caller must NOT report
/// success for a write that silently skipped the stamp (review fix).
pub(crate) fn set_stamp(value: &mut Value, ts: &str) -> Result<(), String> {
    let Some(obj) = value.as_object_mut() else {
        return Err("the object is not a JSON object".to_string());
    };
    let meta = obj
        .entry("metadata")
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    let Some(meta) = meta.as_object_mut() else {
        return Err("metadata: Invalid value: must be an object".to_string());
    };
    meta.insert("deletionTimestamp".into(), Value::String(ts.to_string()));
    Ok(())
}

/// Merge one entry into `metadata.annotations` (existing map preserved).
/// Fails closed when `metadata` / `annotations` exists but is not an object:
/// a marker write that cannot be represented must surface as an error, never
/// as a no-op followed by a success response (review fix).
pub(crate) fn merge_annotation(value: &mut Value, key: &str, val: &str) -> Result<(), String> {
    let Some(obj) = value.as_object_mut() else {
        return Err("the object is not a JSON object".to_string());
    };
    let meta = obj
        .entry("metadata")
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    let Some(meta) = meta.as_object_mut() else {
        return Err("metadata: Invalid value: must be an object".to_string());
    };
    let annotations = meta
        .entry("annotations")
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    let Some(annotations) = annotations.as_object_mut() else {
        return Err("metadata.annotations: Invalid value: must be an object".to_string());
    };
    annotations.insert(key.to_string(), Value::String(val.to_string()));
    Ok(())
}

/// The object's non-empty `metadata.uid` (absent / empty / non-string =
/// "no opinion", the JSON zero value).
pub(crate) fn object_uid(v: &Value) -> Option<&str> {
    v.pointer("/metadata/uid")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

/// True when `incoming` carries a non-empty `metadata.uid` that differs from
/// the stored object's non-empty uid (uid is immutable upstream). An absent
/// or empty uid on either side is "no opinion".
pub(crate) fn uid_mismatch(stored: &Value, incoming: &Value) -> bool {
    match (object_uid(stored), object_uid(incoming)) {
        (Some(a), Some(b)) => a != b,
        _ => false,
    }
}

/// The other half of the uid fence: carry the stored `metadata.uid` into a
/// body that does not carry it (absent / `null` / empty / non-string = "no
/// opinion"). A full-body replace, a patch that removed the field or an
/// apply whose manager once owned `f:metadata/f:uid` must never blank the
/// server-assigned identity of the object it lands on (upstream resets the
/// ObjectMeta system fields from the old object on every update). Fails
/// closed like [`set_stamp`] when the body cannot hold the field.
pub(crate) fn preserve_uid(stored: &Value, body: &mut Value) -> Result<(), String> {
    let Some(uid) = stored
        .pointer("/metadata/uid")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return Ok(());
    };
    let carried = matches!(
        body.pointer("/metadata/uid"),
        Some(Value::String(s)) if s == uid
    );
    if carried {
        return Ok(());
    }
    if body.get("metadata").map(Value::is_object) != Some(true) {
        return Err("metadata.uid: Invalid value: metadata must be an object".to_string());
    }
    body["metadata"]["uid"] = Value::String(uid.to_string());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn null_and_empty_string_are_unstamped() {
        assert_eq!(stamp_of(&json!({})), Stamp::Unstamped);
        assert_eq!(
            stamp_of(&json!({"metadata": {"deletionTimestamp": null}})),
            Stamp::Unstamped
        );
        assert_eq!(
            stamp_of(&json!({"metadata": {"deletionTimestamp": ""}})),
            Stamp::Unstamped
        );
        assert_eq!(
            stamp_of(&json!({"metadata": {"deletionTimestamp": "2024-01-01T00:00:00Z"}})),
            Stamp::Stamped("2024-01-01T00:00:00Z".into())
        );
    }

    #[test]
    fn guard_adds_changes_and_preserves() {
        let live = json!({"metadata": {"name": "x"}});
        let stamped = json!({"metadata": {"deletionTimestamp": "t1"}});
        // Add -> rejected.
        assert_eq!(
            guard_timestamp(&live, &stamped),
            Err(TimestampViolation::Added)
        );
        // Same value -> unchanged.
        assert_eq!(guard_timestamp(&stamped, &stamped), Ok(None));
        // Different value -> rejected.
        let changed = json!({"metadata": {"deletionTimestamp": "t2"}});
        assert_eq!(
            guard_timestamp(&stamped, &changed),
            Err(TimestampViolation::Changed)
        );
        // Omitted / null -> preserve the stored stamp.
        assert_eq!(guard_timestamp(&stamped, &live), Ok(Some("t1".into())));
        let nulled = json!({"metadata": {"deletionTimestamp": null}});
        assert_eq!(guard_timestamp(&stamped, &nulled), Ok(Some("t1".into())));
        // Unstamped + unstamped -> unchanged.
        assert_eq!(guard_timestamp(&live, &live), Ok(None));
    }

    #[test]
    fn finalizers_shape_and_no_additions_while_terminating() {
        let live = json!({"metadata": {"finalizers": ["a"]}});
        let stamped = json!({"metadata": {"deletionTimestamp": "t", "finalizers": ["a"]}});
        assert_eq!(guard_finalizers(None, &live), Ok(()));
        assert_eq!(
            guard_finalizers(Some(&stamped), &json!({"metadata": {"finalizers": ["a"]}})),
            Ok(())
        );
        assert_eq!(
            guard_finalizers(Some(&stamped), &json!({"metadata": {"finalizers": []}})),
            Ok(())
        );
        assert_eq!(
            guard_finalizers(Some(&stamped), &json!({"metadata": {"finalizers": ["b"]}})),
            Err(FinalizerViolation::AddedWhileDeleting)
        );
        for malformed in [
            json!({"metadata": {"finalizers": "a"}}),
            json!({"metadata": {"finalizers": [1]}}),
            json!({"metadata": {"finalizers": {}}}),
        ] {
            assert_eq!(
                guard_finalizers(None, &malformed),
                Err(FinalizerViolation::Malformed),
                "{malformed}"
            );
        }
    }

    #[test]
    fn uid_mismatch_only_for_two_non_empty_uids() {
        let a = json!({"metadata": {"uid": "u1"}});
        let b = json!({"metadata": {"uid": "u2"}});
        let none = json!({"metadata": {}});
        assert!(uid_mismatch(&a, &b));
        assert!(!uid_mismatch(&a, &a));
        assert!(!uid_mismatch(&a, &none));
        assert!(!uid_mismatch(&none, &b));
    }

    #[test]
    fn preserve_uid_carries_the_stored_identity_into_a_blank_field() {
        let stored = json!({"metadata": {"uid": "u1"}});
        for blank in [
            json!({}),
            json!({"uid": null}),
            json!({"uid": ""}),
            json!({"uid": 7}),
        ] {
            let mut body = json!({"metadata": blank});
            assert_eq!(preserve_uid(&stored, &mut body), Ok(()));
            assert_eq!(body["metadata"]["uid"], json!("u1"), "{blank}");
        }
        // The stored uid itself is untouched; no stored uid is a no-op.
        let mut same = json!({"metadata": {"uid": "u1"}});
        assert_eq!(preserve_uid(&stored, &mut same), Ok(()));
        let mut fresh = json!({"metadata": {"name": "x"}});
        assert_eq!(preserve_uid(&json!({}), &mut fresh), Ok(()));
        assert!(fresh["metadata"].get("uid").is_none());
        // A body that cannot hold the field fails closed.
        let mut malformed = json!({"metadata": "not-an-object"});
        assert!(preserve_uid(&stored, &mut malformed).is_err());
    }

    #[test]
    fn normalize_drops_only_the_zero_stamp() {
        let mut nulled = json!({"metadata": {"deletionTimestamp": null, "name": "x"}});
        normalize_null_timestamp(&mut nulled);
        assert_eq!(nulled, json!({"metadata": {"name": "x"}}));
        let mut stamped = json!({"metadata": {"deletionTimestamp": "t"}});
        normalize_null_timestamp(&mut stamped);
        assert_eq!(stamped["metadata"]["deletionTimestamp"], json!("t"));
    }

    #[test]
    fn stamp_and_marker_writes_fail_closed_on_malformed_metadata() {
        // A non-object `metadata` can never hold the stamp: the write must
        // be reported, never silently skipped.
        let mut malformed = json!({"metadata": "not-an-object"});
        assert!(set_stamp(&mut malformed, "t").is_err());
        let mut malformed_meta = json!({"metadata": {"annotations": "not-an-object"}});
        assert!(merge_annotation(&mut malformed_meta, "k", "v").is_err());

        // Well-formed bodies get the fields.
        let mut ok = json!({"metadata": {"annotations": {"keep": "1"}}});
        assert_eq!(merge_annotation(&mut ok, "k", "v"), Ok(()));
        assert_eq!(ok["metadata"]["annotations"]["keep"], json!("1"));
        assert_eq!(ok["metadata"]["annotations"]["k"], json!("v"));
        assert_eq!(set_stamp(&mut ok, "t"), Ok(()));
        assert_eq!(ok["metadata"]["deletionTimestamp"], json!("t"));
    }
}
