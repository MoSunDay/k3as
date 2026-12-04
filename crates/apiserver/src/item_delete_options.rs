//! `v1.DeleteOptions` request-body support for the DELETE route (TODO
//! **T3.1b**, decision **Q20**; second-round review follow-up).
//!
//! Upstream accepts delete options in TWO transports: the query string
//! (`?resourceVersion=` / `?propagationPolicy=` / `?dryRun=`, the form this
//! server has always served) and a `v1.DeleteOptions` JSON body (the form
//! `kubectl delete --cascade=orphan` and client-go send). This module parses
//! the body and MERGES it with the query:
//!
//!  - `preconditions.uid` (body only) -- the delete must not touch a
//!    recreated incarnation of the same name (upstream `Preconditions.UID`);
//!  - `preconditions.resourceVersion` -- merged with `?resourceVersion=`;
//!  - `propagationPolicy` -- merged with `?propagationPolicy=`; the merged
//!    value (either transport) must be exactly `Background` / `Foreground`
//!    / `Orphan` (upstream `ValidateDeletionPropagationPolicy`: an unknown
//!    value used to be read as "not Orphan" and silently took the default
//!    cascade);
//!  - `?orphanDependents=true|false` -- the deprecated twin of the policy
//!    (query form only; review fix: it used to be never read, so `true`
//!    silently cascaded). Strictly typed (`400` otherwise) and applied ONLY
//!    when no policy was given (upstream lets the policy win);
//!  - `dryRun` (`[]string`) -- concatenated with `?dryRun=`.
//!
//! Fail-closed contract:
//!  - an EMPTY body (or `{}` / `null`) is fully compatible: no options;
//!  - a malformed body is a `400 Invalid` BEFORE any read or write -- a
//!    non-object body, an unexpected `kind`, a non-object `preconditions`,
//!    a non-string `uid` / `resourceVersion` / `propagationPolicy`, a
//!    non-numeric `resourceVersion`, a non-string `dryRun` element;
//!  - when the SAME option is carried by both transports with DIFFERENT
//!    values the request is ambiguous -> `400` (never a silent pick);
//!  - a `uid` / `resourceVersion` that does not match the live object is a
//!    `409 Conflict` with ZERO writes (checked in `item_delete::do_delete`
//!    against the revision just read, exactly like the query form).

use serde_json::Value;

use crate::item_delete_reply::{
    bound_grace_period, delete_cas_revision, delete_grace_period, delete_orphan_dependents,
    DeleteParams,
};

/// The supported `propagationPolicy` vocabulary (upstream
/// `DeletionPropagation`): `Foreground` is accepted and simplified to
/// `Background` by the delete loop (Q20); the other two are acted on.
const PROPAGATION_POLICIES: [&str; 3] = ["Background", "Foreground", "Orphan"];

/// The `?propagationPolicy=` query value with an EMPTY string normalized to
/// "unspecified" (upstream `""`), so the body may still carry the option
/// instead of "disagreeing" with an empty query value.
fn query_policy(params: &DeleteParams) -> Option<String> {
    params
        .propagation_policy
        .as_deref()
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// Exact, case-sensitive membership (upstream unmarshals the string into
/// the `DeletionPropagation` enum: any other value is a `400 Invalid`).
fn validate_propagation_policy(policy: &str) -> Result<String, String> {
    if PROPAGATION_POLICIES.contains(&policy) {
        Ok(policy.to_string())
    } else {
        Err(format!(
            "propagationPolicy: Invalid value: {policy:?}: must be one of Background, Foreground, \
             Orphan"
        ))
    }
}

/// The merged delete options of one DELETE request.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct DeleteOptions {
    /// `preconditions.uid`: the live object must carry exactly this uid.
    pub uid: Option<String>,
    /// `preconditions.resourceVersion` + `?resourceVersion=` CAS revision.
    pub resource_version: Option<u64>,
    /// `propagationPolicy` (`Orphan` / `Background` / `Foreground` --
    /// validated vocabulary) or, when no policy was given, the deprecated
    /// `?orphanDependents=` twin mapped onto it (`true` -> `Orphan`,
    /// `false` -> `Background`).
    pub propagation_policy: Option<String>,
    /// `dryRun` values from both transports (empty = real delete).
    pub dry_run: Vec<String>,
    /// `gracePeriodSeconds` + `?gracePeriodSeconds=` (third-round review):
    /// strictly typed and bounded; accepted but not acted on (Q59 -- this
    /// server has no graceful-termination timing).
    pub grace_period_seconds: Option<u64>,
}

/// Merge the query parameters with an optional `v1.DeleteOptions` body.
pub(crate) fn merge(params: &DeleteParams, body: &[u8]) -> Result<DeleteOptions, String> {
    let body = parse_body(body)?;
    let resource_version = match (delete_cas_revision(params)?, body.resource_version) {
        (Some(query), Some(from_body)) if query != from_body => {
            return Err(format!(
                "preconditions.resourceVersion: Invalid value: the query parameter ({query}) and \
                 the DeleteOptions body ({from_body}) disagree"
            ))
        }
        (Some(query), _) => Some(query),
        (_, from_body) => from_body,
    };
    let propagation_policy = match (query_policy(params), body.propagation_policy) {
        (Some(query), Some(from_body)) if query != from_body => {
            return Err(format!(
                "propagationPolicy: Invalid value: the query parameter ({query:?}) and the \
                 DeleteOptions body ({from_body:?}) disagree"
            ))
        }
        (Some(query), _) => Some(query),
        (_, from_body) => from_body,
    };
    // Strict vocabulary (upstream `ValidateDeletionPropagationPolicy`): the
    // merged value -- whichever transport carried it -- must be exactly one
    // of the three known policies. Review fix: an unknown value used to be
    // read as "not Orphan" and silently took the default cascade.
    // The deprecated `?orphanDependents=` twin is typed in EVERY case (a
    // malformed value is a `400`, never silently ignored) but applied ONLY
    // when no policy was given: upstream lets the policy win.
    let orphan_dependents = delete_orphan_dependents(params)?;
    let propagation_policy = match propagation_policy {
        Some(policy) => Some(validate_propagation_policy(&policy)?),
        None => orphan_dependents.map(|orphan| {
            if orphan {
                "Orphan".to_string()
            } else {
                "Background".to_string()
            }
        }),
    };
    let grace_period_seconds = match (delete_grace_period(params)?, body.grace_period_seconds) {
        (Some(query), Some(from_body)) if query != from_body => {
            return Err(format!(
                "gracePeriodSeconds: Invalid value: the query parameter ({query}) and the \
                 DeleteOptions body ({from_body}) disagree"
            ))
        }
        (Some(query), _) => Some(query),
        (_, from_body) => from_body,
    };
    let mut dry_run = params.dry_run.values().to_vec();
    dry_run.extend(body.dry_run);
    Ok(DeleteOptions {
        uid: body.uid,
        resource_version,
        propagation_policy,
        dry_run,
        grace_period_seconds,
    })
}

/// Parse the body. An empty / whitespace-only body is "no options".
fn parse_body(body: &[u8]) -> Result<DeleteOptions, String> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(DeleteOptions::default());
    }
    let value: Value = serde_json::from_slice(body)
        .map_err(|e| format!("DeleteOptions: Invalid value: the body is not valid JSON: {e}"))?;
    let Value::Object(fields) = &value else {
        // `null` is the JSON zero value: no options (empty-body parity).
        if value.is_null() {
            return Ok(DeleteOptions::default());
        }
        return Err("DeleteOptions: Invalid value: the body must be a JSON object".to_string());
    };
    match fields.get("kind") {
        None | Some(Value::Null) => {}
        Some(Value::String(kind)) if kind == "DeleteOptions" => {}
        Some(other) => {
            return Err(format!(
                "DeleteOptions.kind: Invalid value: {other}: must be DeleteOptions"
            ))
        }
    }
    let mut out = DeleteOptions::default();
    match fields.get("preconditions") {
        None | Some(Value::Null) => {}
        Some(Value::Object(pre)) => {
            out.uid = match pre.get("uid") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) if s.is_empty() => None,
                Some(Value::String(s)) => Some(s.clone()),
                Some(other) => {
                    return Err(format!(
                        "preconditions.uid: Invalid value: {other}: must be a string"
                    ))
                }
            };
            out.resource_version = match pre.get("resourceVersion") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) if s.is_empty() => None,
                Some(Value::String(s)) => Some(s.parse::<u64>().map_err(|_| {
                    format!(
                        "preconditions.resourceVersion: Invalid value: {s:?}: must be a string \
                         holding a non-negative integer"
                    )
                })?),
                Some(other) => {
                    return Err(format!(
                        "preconditions.resourceVersion: Invalid value: {other}: must be a string \
                         holding a non-negative integer"
                    ))
                }
            };
        }
        Some(other) => {
            return Err(format!(
                "preconditions: Invalid value: {other}: must be an object"
            ))
        }
    }
    out.propagation_policy = match fields.get("propagationPolicy") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(other) => {
            return Err(format!(
                "propagationPolicy: Invalid value: {other}: must be a string"
            ))
        }
    };
    out.grace_period_seconds = match fields.get("gracePeriodSeconds") {
        None | Some(Value::Null) => None,
        // Upstream `*int64`: a JSON integer only (a string / bool / float /
        // negative is a client error, never a silently ignored option).
        Some(Value::Number(n)) => match n.as_u64() {
            Some(seconds) => Some(bound_grace_period(seconds)?),
            None => {
                return Err(format!(
                    "gracePeriodSeconds: Invalid value: {n}: must be a non-negative integer"
                ))
            }
        },
        Some(other) => {
            return Err(format!(
                "gracePeriodSeconds: Invalid value: {other}: must be a non-negative integer"
            ))
        }
    };
    match fields.get("dryRun") {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => {
            for item in items {
                match item {
                    Value::String(s) => out.dry_run.push(s.clone()),
                    other => {
                        return Err(format!(
                            "dryRun: Invalid value: {other}: must be an array of strings"
                        ))
                    }
                }
            }
        }
        Some(other) => {
            return Err(format!(
                "dryRun: Invalid value: {other}: must be an array of strings"
            ))
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::{merge, parse_body};
    use crate::item_delete_reply::DeleteParams;
    use axum::extract::Query;

    fn params(query: &str) -> DeleteParams {
        let uri: axum::http::Uri = format!("/api/v1/nodes/x?{query}").parse().unwrap();
        Query::<DeleteParams>::try_from_uri(&uri).unwrap().0
    }

    #[test]
    fn empty_body_is_fully_compatible() {
        for body in ["", "   ", "{}", "null"] {
            let merged = merge(&params(""), body.as_bytes()).unwrap();
            assert_eq!(merged, super::DeleteOptions::default(), "body={body:?}");
        }
    }

    #[test]
    fn body_preconditions_are_merged_with_the_query() {
        let body =
            r#"{"kind":"DeleteOptions","preconditions":{"uid":"u-1","resourceVersion":"7"}}"#;
        let merged = merge(&params(""), body.as_bytes()).unwrap();
        assert_eq!(merged.uid.as_deref(), Some("u-1"));
        assert_eq!(merged.resource_version, Some(7));
        // The query form still wins when the body says nothing.
        let merged = merge(&params("resourceVersion=9"), b"{}").unwrap();
        assert_eq!(merged.resource_version, Some(9));
        // Both transports agreeing is fine.
        let merged = merge(&params("resourceVersion=7"), body.as_bytes()).unwrap();
        assert_eq!(merged.resource_version, Some(7));
    }

    #[test]
    fn disagreeing_transports_and_malformed_values_are_rejected() {
        let body = r#"{"preconditions":{"uid":"u-1","resourceVersion":"7"}}"#;
        assert!(merge(&params("resourceVersion=8"), body.as_bytes()).is_err());
        assert!(merge(
            &params("propagationPolicy=Orphan"),
            br#"{"propagationPolicy":"Background"}"#
        )
        .is_err());
        for bad in [
            "[]",
            "42",
            r#"{"kind":"Pod"}"#,
            r#"{"preconditions":"x"}"#,
            r#"{"preconditions":{"uid":5}}"#,
            r#"{"preconditions":{"resourceVersion":7}}"#,
            r#"{"preconditions":{"resourceVersion":"abc"}}"#,
            r#"{"propagationPolicy":[]}"#,
            r#"{"dryRun":"All"}"#,
            r#"{"dryRun":[5]}"#,
        ] {
            assert!(parse_body(bad.as_bytes()).is_err(), "body={bad}");
        }
        assert!(parse_body(b"{not json").is_err());
    }

    #[test]
    fn grace_period_from_body_and_query_is_typed_bounded_and_merged() {
        // Body form: a JSON integer, bounded like the query form.
        let merged = merge(&params(""), br#"{"gracePeriodSeconds":30}"#).unwrap();
        assert_eq!(merged.grace_period_seconds, Some(30));
        let merged = merge(&params(""), br#"{"gracePeriodSeconds":0}"#).unwrap();
        assert_eq!(merged.grace_period_seconds, Some(0));
        // Disagreeing transports are ambiguous -> 400; agreeing is fine.
        assert!(merge(
            &params("gracePeriodSeconds=5"),
            br#"{"gracePeriodSeconds":30}"#
        )
        .is_err());
        let merged = merge(
            &params("gracePeriodSeconds=30"),
            br#"{"gracePeriodSeconds":30}"#,
        )
        .unwrap();
        assert_eq!(merged.grace_period_seconds, Some(30));
        // Query alone still parses (and an empty body stays compatible).
        let merged = merge(&params("gracePeriodSeconds=7"), b"").unwrap();
        assert_eq!(merged.grace_period_seconds, Some(7));
        for bad in [
            r#"{"gracePeriodSeconds":"30"}"#,
            r#"{"gracePeriodSeconds":-1}"#,
            r#"{"gracePeriodSeconds":1.5}"#,
            r#"{"gracePeriodSeconds":true}"#,
            r#"{"gracePeriodSeconds":[]}"#,
        ] {
            assert!(parse_body(bad.as_bytes()).is_err(), "body={bad}");
        }
        // Over the bound is a client error in BOTH transports.
        let over = (crate::item_delete_reply::MAX_DELETE_GRACE_SECONDS + 1).to_string();
        assert!(parse_body(format!(r#"{{"gracePeriodSeconds":{over}}}"#).as_bytes()).is_err());
        assert!(merge(&params(&format!("gracePeriodSeconds={over}")), b"").is_err());
        // `null` is the zero value (no option).
        assert_eq!(
            parse_body(br#"{"gracePeriodSeconds":null}"#)
                .unwrap()
                .grace_period_seconds,
            None
        );
    }

    #[test]
    fn dry_run_values_from_both_transports_are_concatenated() {
        let merged = merge(&params("dryRun=All"), br#"{"dryRun":["All"]}"#).unwrap();
        assert_eq!(merged.dry_run, vec!["All".to_string(), "All".to_string()]);
        assert!(crate::item_delete_reply::dry_run_values(&merged.dry_run).unwrap());
        // An invalid body value fails the same validation as the query.
        let merged = merge(&params(""), br#"{"dryRun":["Nope"]}"#).unwrap();
        assert!(crate::item_delete_reply::dry_run_values(&merged.dry_run).is_err());
    }

    /// Review fix: an unknown `propagationPolicy` used to be read as "not
    /// Orphan" (the default cascade) -- upstream rejects it (exact,
    /// case-sensitive membership, either transport).
    #[test]
    fn propagation_policy_vocabulary_is_validated_from_both_transports() {
        const ALLOWED: &str = "must be one of Background, Foreground, Orphan";
        for bad in ["orphan", "background", "ORPHAN", "Bogus"] {
            let err = merge(&params(&format!("propagationPolicy={bad}")), b"").unwrap_err();
            assert!(
                err.contains("propagationPolicy: Invalid value") && err.contains(ALLOWED),
                "{bad}: {err}"
            );
        }
        let err = merge(&params(""), br#"{"propagationPolicy":"bogus"}"#).unwrap_err();
        assert!(err.contains(ALLOWED), "body: {err}");
        // Every known value passes through verbatim (Foreground included:
        // the delete loop simplifies it, not the parser).
        for ok in ["Background", "Foreground", "Orphan"] {
            assert_eq!(
                merge(&params(&format!("propagationPolicy={ok}")), b"")
                    .unwrap()
                    .propagation_policy
                    .as_deref(),
                Some(ok)
            );
        }
        assert_eq!(
            merge(&params(""), br#"{"propagationPolicy":"Foreground"}"#)
                .unwrap()
                .propagation_policy
                .as_deref(),
            Some("Foreground")
        );
        // An EMPTY query value is "unspecified": no policy by itself, and
        // the body may still carry one (no "disagree" against `""`).
        assert_eq!(
            merge(&params("propagationPolicy="), b"")
                .unwrap()
                .propagation_policy,
            None
        );
        assert_eq!(
            merge(
                &params("propagationPolicy="),
                br#"{"propagationPolicy":"Orphan"}"#
            )
            .unwrap()
            .propagation_policy
            .as_deref(),
            Some("Orphan")
        );
    }

    /// Review fix: `?orphanDependents=` used to be never read (`true`
    /// silently cascaded). It maps onto the policy ONLY when no policy was
    /// given (upstream lets the policy win); a malformed value is a `400`
    /// even when a policy is present (never a silently ignored option).
    #[test]
    fn orphan_dependents_twin_is_typed_and_yields_to_the_policy() {
        let policy = |query: &str| merge(&params(query), b"").unwrap().propagation_policy;
        assert_eq!(policy("orphanDependents=true").as_deref(), Some("Orphan"));
        assert_eq!(
            policy("orphanDependents=false").as_deref(),
            Some("Background")
        );
        // Case-insensitive spellings, like upstream `ParseBool` (the bare
        // `1` / `t` / `f` forms are NOT accepted: strict typing).
        assert_eq!(policy("orphanDependents=True").as_deref(), Some("Orphan"));
        assert_eq!(
            policy("orphanDependents=FALSE").as_deref(),
            Some("Background")
        );
        // Empty / absent = unspecified.
        assert_eq!(policy("orphanDependents="), None);
        assert_eq!(policy(""), None);
        // Malformed -> 400 Invalid, never a silent cascade.
        for bad in ["yes", "1", "0", "t", "orphan"] {
            let err = merge(&params(&format!("orphanDependents={bad}")), b"").unwrap_err();
            assert!(
                err.contains("orphanDependents: Invalid value")
                    && err.contains("must be true or false"),
                "{bad}: {err}"
            );
        }
        assert!(merge(
            &params("orphanDependents=yes&propagationPolicy=Orphan"),
            b""
        )
        .is_err());
        // An explicit policy wins over the twin -- query AND body form.
        assert_eq!(
            policy("orphanDependents=true&propagationPolicy=Foreground").as_deref(),
            Some("Foreground")
        );
        assert_eq!(
            merge(
                &params("orphanDependents=true"),
                br#"{"propagationPolicy":"Foreground"}"#
            )
            .unwrap()
            .propagation_policy
            .as_deref(),
            Some("Foreground")
        );
    }
}
