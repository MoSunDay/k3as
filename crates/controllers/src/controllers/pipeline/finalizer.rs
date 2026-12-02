//! The canary release's `init-pro.io/canary-cleanup` finalizer on its
//! `ServicePipeline` (TODO **T8.5**, decision **Q58**).
//!
//! Split out of [`super::commit`], whose commit-point protocol depends on
//! it: `canary::roll` adds the finalizer ([`ensure_finalizer`]) BEFORE the
//! first child exists, so a DELETE turns into a `Terminating` wait that
//! `canary::cleanup_on_delete` settles (children recycled, split reset,
//! finalizer dropped) instead of a hard delete that would take the
//! release's record of the split with it. The items are re-exported by
//! `commit` (`commit::CANARY_FINALIZER`, ...) so the canary modules keep
//! one commit-facing import.
//!
//! Pure helpers over raw JSON + one CAS write, no classes (project
//! convention).

use std::sync::Arc;

use serde_json::{json, Value};
use storage::Key;

use crate::client::Client;
use crate::error::ControllerError;

/// Finalizer the canary release holds on its `ServicePipeline` (T8.5
/// review defect: a deleted pipeline used to take its record of the split
/// with it and leave the operator's `TrafficSplit` weighting a Service the
/// GC cascade was about to remove). Added by `canary::roll` BEFORE the
/// first child exists, so a DELETE turns into a `Terminating` wait
/// (`metadata.deletionTimestamp`) instead of a hard delete, and
/// `canary::cleanup_on_delete` runs the committed cleanup before the
/// object is let go ([`remove_finalizer`] + the terminal delete).
pub(super) const CANARY_FINALIZER: &str = "init-pro.io/canary-cleanup";

/// True when `sp` carries `finalizer` in `metadata.finalizers`.
pub(super) fn has_finalizer(sp: &Value, finalizer: &str) -> bool {
    sp.pointer("/metadata/finalizers")
        .and_then(Value::as_array)
        .is_some_and(|list| list.iter().any(|f| f.as_str() == Some(finalizer)))
}

/// Add `finalizer` to `metadata.finalizers` (pure mutation); returns
/// whether the value changed. A malformed (non-array) list is left alone:
/// the apiserver rejects such a body, and the controller must not "fix"
/// an operator's object on its own.
pub(super) fn add_finalizer(sp: &mut Value, finalizer: &str) -> bool {
    let Some(meta) = sp.get_mut("metadata").and_then(Value::as_object_mut) else {
        return false;
    };
    match meta.get_mut("finalizers").and_then(Value::as_array_mut) {
        Some(list) => {
            if list.iter().any(|f| f.as_str() == Some(finalizer)) {
                return false;
            }
            list.push(json!(finalizer));
            true
        }
        None => {
            if meta.get("finalizers").is_some_and(|v| !v.is_null()) {
                return false; // malformed: never touch
            }
            meta.insert("finalizers".into(), json!([finalizer]));
            true
        }
    }
}

/// Remove `finalizer` from `metadata.finalizers` (pure mutation); returns
/// whether the value changed. A malformed list is left alone.
pub(super) fn remove_finalizer(sp: &mut Value, finalizer: &str) -> bool {
    let Some(meta) = sp.get_mut("metadata").and_then(Value::as_object_mut) else {
        return false;
    };
    let Some(list) = meta.get_mut("finalizers").and_then(Value::as_array_mut) else {
        return false;
    };
    let before = list.len();
    list.retain(|f| f.as_str() != Some(finalizer));
    before != list.len()
}

/// True when nothing would keep the object alive once our finalizer is
/// gone: `metadata.finalizers` is absent, `null` or an empty array (a
/// malformed value is NOT empty -- the object is left to its owner).
pub(super) fn finalizers_empty(sp: &Value) -> bool {
    match sp.pointer("/metadata/finalizers") {
        None | Some(Value::Null) => true,
        Some(Value::Array(list)) => list.is_empty(),
        Some(_) => false,
    }
}

/// CAS-add [`CANARY_FINALIZER`] to the pipeline (`sp` is the pass's CAS
/// base). Returns the object the caller must keep working with: the stored
/// result on a real write, the input when the finalizer was already there.
/// A CAS race is a Conflict so the worker requeues and the roll re-decides
/// on the fresh object -- no child is ever created without the finalizer.
pub(super) async fn ensure_finalizer(
    client: &Arc<dyn Client>,
    key: &Key,
    sp: &Value,
) -> Result<Value, ControllerError> {
    let mut next = sp.clone();
    if !add_finalizer(&mut next, CANARY_FINALIZER) {
        return Ok(next);
    }
    client
        .update(key, next, crate::object::resource_version(sp))
        .await
        .map_err(|e| {
            if e.is_conflict() {
                ControllerError::Conflict(format!(
                    "pipeline finalizer write raced on {}",
                    key.as_path()
                ))
            } else {
                e
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn add_and_remove_are_idempotent_and_keep_foreign_finalizers() {
        let mut sp = json!({"metadata": {"name": "web"}});
        assert!(!has_finalizer(&sp, CANARY_FINALIZER));
        assert!(add_finalizer(&mut sp, CANARY_FINALIZER));
        assert!(
            !add_finalizer(&mut sp, CANARY_FINALIZER),
            "second add is a no-op"
        );
        assert!(has_finalizer(&sp, CANARY_FINALIZER));

        sp["metadata"]["finalizers"] = json!(["other.example/hold", CANARY_FINALIZER]);
        assert!(remove_finalizer(&mut sp, CANARY_FINALIZER));
        assert!(!remove_finalizer(&mut sp, CANARY_FINALIZER));
        assert_eq!(
            sp.pointer("/metadata/finalizers"),
            Some(&json!(["other.example/hold"]))
        );
        assert!(
            !finalizers_empty(&sp),
            "a foreign finalizer still holds the object"
        );
        assert!(remove_finalizer(&mut sp, "other.example/hold"));
        assert!(finalizers_empty(&sp));
        assert!(finalizers_empty(&json!({"metadata": {"finalizers": null}})));
    }

    #[test]
    fn a_malformed_finalizer_list_is_never_touched() {
        let mut sp = json!({"metadata": {"finalizers": "nope"}});
        assert!(!add_finalizer(&mut sp, CANARY_FINALIZER));
        assert!(!remove_finalizer(&mut sp, CANARY_FINALIZER));
        assert_eq!(sp.pointer("/metadata/finalizers"), Some(&json!("nope")));
        assert!(!finalizers_empty(&sp), "malformed counts as held");
        let mut bare = json!({"metadata": {}});
        assert!(add_finalizer(&mut bare, CANARY_FINALIZER));
        assert_eq!(
            bare.pointer("/metadata/finalizers"),
            Some(&json!([CANARY_FINALIZER]))
        );
    }
}
