//! Shared `?dryRun=` contract for every non-DELETE write route (TODO
//! **T1.2b** / **T1.2c**, decision **Q59** supported subset).
//!
//! The DELETE route implements a REAL dry-run projection
//! (`item_delete_projection::dry_run_response`: the body a delete would answer, with
//! ZERO writes and no tunnel-state change). Every OTHER write route -- POST
//! create, PUT replace, PATCH, server-side apply, the `status` subresources
//! and `pods/binding` -- is NOT projected in this subset: a `?dryRun=All`
//! request answers `400 Unsupported` BEFORE any read, write or tunnel side
//! effect. Silently ignoring the parameter (the pre-fix behavior) performed
//! the REAL write, which is the one thing a dry-run must never do.
//!
//! Fail-closed parsing (the DELETE route shares [`validate`]):
//!   - every value must be `All` (`metav1.DryRunAll`); anything else --
//!     including an empty value -- is `400 Invalid`, never a silent write;
//!   - a REPEATED `?dryRun=` key is rejected by the typed query extractor
//!     (serde's `duplicate_field`), which is also a `400` with zero writes
//!     (the handler never runs).

use axum::http::StatusCode;
use axum::response::Response;

use crate::error::status_failure;

/// The only dry-run mode upstream accepts (`metav1.DryRunAll`).
pub(crate) const DRY_RUN_ALL: &str = "All";

/// Validate a `?dryRun=` value list: every value must be `All`. An empty
/// list means "no dry run requested". The message keeps the upstream
/// `Invalid value: <v>: unsupported dry run mode` shape.
pub(crate) fn validate(values: &[String]) -> Result<(), String> {
    for mode in values {
        if mode != DRY_RUN_ALL {
            return Err(format!(
                "dryRun: Invalid value: {mode:?}: unsupported dry run mode (only \"All\" is \
                 supported)"
            ));
        }
    }
    Ok(())
}

/// `Some(response)` when a write route that does NOT implement dry-run
/// projection was asked to dry-run: `400 Invalid` for a malformed value,
/// `400 Unsupported` for the valid `All` mode. `None` = no dry run
/// requested, the caller may proceed with the real write.
pub(crate) fn reject(values: &[String]) -> Option<Response> {
    if values.is_empty() {
        return None;
    }
    if let Err(message) = validate(values) {
        return Some(status_failure(StatusCode::BAD_REQUEST, "Invalid", message));
    }
    Some(unsupported())
}

/// [`reject`] for a single raw query value (the `HashMap` query routes).
pub(crate) fn reject_value(value: Option<&str>) -> Option<Response> {
    let values: Vec<String> = value.map(|v| vec![v.to_string()]).unwrap_or_default();
    reject(&values)
}

/// The canonical `400 Unsupported` answer: the request was understood, the
/// write was NOT performed, and no state changed.
fn unsupported() -> Response {
    status_failure(
        StatusCode::BAD_REQUEST,
        "Unsupported",
        "dryRun: Invalid value: \"All\": dry-run is not supported on this endpoint (Q59 \
         supported subset); the write was NOT performed"
            .to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::{reject, reject_value, validate};

    fn values(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn absent_means_no_dry_run() {
        assert!(reject(&values(&[])).is_none());
        assert!(reject_value(None).is_none());
        assert_eq!(validate(&[]), Ok(()));
    }

    #[test]
    fn all_is_unsupported_but_explicit() {
        let response = reject(&values(&["All"])).expect("dryRun=All must not be ignored");
        assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
    }

    #[test]
    fn anything_else_is_invalid() {
        for bad in ["", "all", "Foo", "ALL"] {
            let response = reject(&values(&[bad])).expect("malformed value must be rejected");
            assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
        }
        assert!(reject_value(Some("All")).is_some());
        assert!(reject_value(Some("nope")).is_some());
    }
}
