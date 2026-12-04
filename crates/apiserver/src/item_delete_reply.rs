//! DELETE request parameters and wire replies (TODO **T3.1b**, decision
//! **Q20**) -- the vocabulary shared by the delete loop
//! ([`crate::item_delete::do_delete`]) and the Orphan marker plumbing
//! ([`crate::item_orphan`]): the `?resourceVersion=` / `?dryRun=` /
//! `?propagationPolicy=` / `?gracePeriodSeconds=` parsing (strictly typed:
//! a malformed value is a `400 Invalid` BEFORE any read or write, never a
//! silent unconditional delete; the grace period is accepted, not acted on,
//! Q59), the [`DeleteOutcome`] a delete mode answers with, and the response
//! projections (`200` with the stored / removed object, idempotent `404`,
//! storage-shaped `409`, fail-closed `422`).
//! Split out of `item_delete.rs` for the file-size cap (the `item_http.rs`
//! precedent).

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::de::{SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use std::fmt;

use crate::error::{storage_error, ApiError};
use crate::state::{set_resource_version, set_type_meta};

/// `DELETE /<item>?resourceVersion=&propagationPolicy=&dryRun=`.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct DeleteParams {
    /// Optional `?resourceVersion=` CAS precondition. Parsed by
    /// [`delete_cas_revision`] -- never with a bare `.ok()`: a malformed
    /// value must be a `400 Invalid`, not a silent unconditional delete.
    #[serde(default, rename = "resourceVersion")]
    pub resource_version: Option<String>,
    /// Deletion propagation policy (T3.1b, Q20): `Orphan` strips
    /// ownerReferences instead of cascading; `Background` (and `Foreground`,
    /// treated as Background in v1) is the default hard delete.
    #[serde(default, rename = "propagationPolicy")]
    pub propagation_policy: Option<String>,
    /// `?dryRun=All` (upstream `[]string`): project the delete answer
    /// without any write. Any other value is a `400 Invalid` ([`dry_run`]).
    #[serde(default, rename = "dryRun")]
    pub dry_run: DryRunValues,
    /// `?gracePeriodSeconds=` (`v1.DeleteOptions.gracePeriodSeconds`,
    /// third-round review): parsed by [`delete_grace_period`] -- strictly
    /// typed and bounded; accepted but not acted on (the server has no
    /// graceful-termination timing, Q59).
    #[serde(default, rename = "gracePeriodSeconds")]
    pub grace_period_seconds: Option<String>,
    /// `?orphanDependents=true|false` — the deprecated upstream twin of
    /// `propagationPolicy` (review fix: it used to be never read, so
    /// `?orphanDependents=true` silently cascaded). Parsed by
    /// [`delete_orphan_dependents`]; applied ONLY when no
    /// `propagationPolicy` was given (upstream lets the policy win).
    #[serde(default, rename = "orphanDependents")]
    pub orphan_dependents: Option<String>,
}

/// Upper bound on a client-asked `gracePeriodSeconds` (mirrors the
/// `MAX_WATCH_SECONDS` posture in `collection.rs`: a typo must not ask for
/// a nonsensical grace period; upstream has no bound but clamps to the
/// object's deletionGracePeriodSeconds, which this server does not model).
pub(crate) const MAX_DELETE_GRACE_SECONDS: u64 = 3600;

/// The `?dryRun=` values. The query-string deserializer hands a single
/// value over as a STRING, so a bare `Vec<String>` made the extractor reject
/// the common kubectl form `?dryRun=All` with a plain-text `400` before the
/// handler ran; the visitor accepts that string form (and a list, for a
/// JSON-shaped deserializer). Which values are valid is [`dry_run`]'s call.
#[derive(Debug, Default, Clone)]
pub(crate) struct DryRunValues(Vec<String>);

impl DryRunValues {
    /// The captured values, in wire order (empty = no `?dryRun=` at all).
    pub(crate) fn values(&self) -> &[String] {
        &self.0
    }
}

impl<'de> Deserialize<'de> for DryRunValues {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct Values;
        impl<'de> Visitor<'de> for Values {
            type Value = DryRunValues;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a dry-run mode or a list of dry-run modes")
            }

            fn visit_str<E>(self, v: &str) -> Result<DryRunValues, E>
            where
                E: serde::de::Error,
            {
                Ok(DryRunValues(vec![v.to_string()]))
            }

            fn visit_unit<E>(self) -> Result<DryRunValues, E>
            where
                E: serde::de::Error,
            {
                Ok(DryRunValues::default())
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<DryRunValues, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut out = Vec::new();
                while let Some(v) = seq.next_element::<String>()? {
                    out.push(v);
                }
                Ok(DryRunValues(out))
            }
        }
        deserializer.deserialize_any(Values)
    }
}

/// Wire-type rule shared with `metadata.resourceVersion` on PUT/PATCH
/// (`patch_conflict::InvalidRv`): the value must be a string holding a
/// non-negative integer. An absent parameter OR an empty value means "no
/// precondition" (upstream `Preconditions.ResourceVersion == ""`), so the
/// delete stays unconditional exactly as before. A malformed value is a
/// `400 Invalid` BEFORE any read or write -- it must never degrade to
/// `None` (the old `.ok()` behavior silently performed an unconditional
/// delete). `"0"` is a *valid* precondition and keeps the existing contract:
/// the storage CAS compares against revision 0, which no live object has, so
/// a `?resourceVersion=0` DELETE answers `409 Conflict` (the upstream
/// rv=0-as-unconditional reading is a recorded, deliberately unencoded
/// divergence -- see the CHANGELOG ledger -- not changed here).
pub(crate) fn delete_cas_revision(params: &DeleteParams) -> Result<Option<u64>, String> {
    match params.resource_version.as_deref() {
        None | Some("") => Ok(None),
        Some(rv) => rv.parse::<u64>().map(Some).map_err(|_| {
            format!(
                "metadata.resourceVersion: Invalid value: {rv:?}: must be a string holding a \
                 non-negative integer"
            )
        }),
    }
}

/// Parse `?gracePeriodSeconds=` (upstream `v1.DeleteOptions.gracePeriodSeconds`,
/// `*int64`; third-round review -- the parameter used to be dropped
/// unparsed). Strict wire typing: absent / empty = unspecified; the value
/// must be a non-negative integer no greater than [`MAX_DELETE_GRACE_SECONDS`]
/// (a string / float / negative / over-bound value is a `400 Invalid` BEFORE
/// any read or write, exactly like `?resourceVersion=`). `0` is valid
/// (upstream: delete immediately). The parsed value is accepted but NOT
/// acted on: this server has no graceful-termination timing (Q59), so a
/// bound is what stands between a typo and a silent promise.
pub(crate) fn delete_grace_period(params: &DeleteParams) -> Result<Option<u64>, String> {
    match params.grace_period_seconds.as_deref() {
        None | Some("") => Ok(None),
        Some(raw) => raw
            .parse::<u64>()
            .map_err(|_| {
                format!(
                    "gracePeriodSeconds: Invalid value: {raw:?}: must be a non-negative integer"
                )
            })
            .and_then(bound_grace_period)
            .map(Some),
    }
}

/// Parse `?orphanDependents=true|false` (upstream `v1.DeleteOptions.
/// orphanDependents`, `*bool` -- deprecated in favour of
/// `propagationPolicy` but still what older clients send). Review fix: the
/// parameter used to be never read, so `?orphanDependents=true` silently
/// cascaded. Strict wire typing: absent / empty = unspecified; the value
/// must be a `bool` (`true` / `false`, case-insensitive); anything else is
/// a `400 Invalid` BEFORE any read or write. The parsed value is applied
/// ONLY when no `propagationPolicy` was given (upstream lets the policy
/// win -- `item_delete_options::merge`).
pub(crate) fn delete_orphan_dependents(params: &DeleteParams) -> Result<Option<bool>, String> {
    match params.orphan_dependents.as_deref() {
        None | Some("") => Ok(None),
        Some(raw) => match raw.to_ascii_lowercase().as_str() {
            "true" => Ok(Some(true)),
            "false" => Ok(Some(false)),
            _ => Err(format!(
                "orphanDependents: Invalid value: {raw:?}: must be true or false"
            )),
        },
    }
}

/// The bound half of [`delete_grace_period`], shared with the
/// `DeleteOptions` BODY form (`item_delete_options::parse_body`, which gets
/// a JSON number).
pub(crate) fn bound_grace_period(seconds: u64) -> Result<u64, String> {
    if seconds > MAX_DELETE_GRACE_SECONDS {
        return Err(format!(
            "gracePeriodSeconds: Invalid value: {seconds}: must be no greater than \
             {MAX_DELETE_GRACE_SECONDS}"
        ));
    }
    Ok(seconds)
}

/// Parse `?dryRun=` (upstream `ValidateDryRun`): absent = off; every value
/// must be `All`; anything else is an invalid value (400, before any read).
/// Takes the MERGED value list (the `DeleteOptions` body and the query
/// string are concatenated first -- see `item_delete_options`).
pub(crate) fn dry_run_values(values: &[String]) -> Result<bool, String> {
    crate::dry_run::validate(values)?;
    Ok(!values.is_empty())
}

/// Result of a delete helper: the wire response plus whether the storage
/// delete confirmed the object is GONE (the only state in which Node tunnel
/// state may be dropped -- review fix: a soft/failed delete keeps it).
pub(crate) type DeleteResult = (Response, bool);

/// What a delete mode helper decided.
pub(crate) enum DeleteOutcome {
    /// The delete is finished: the wire response (+ "object confirmed gone").
    Done(DeleteResult),
    /// A concurrent write won the CAS after the fresh read: the caller must
    /// re-read the object and re-decide the delete mode (never retry blind).
    Retry,
}

/// The `409 Conflict` for a stale caller RV: the exact storage `Conflict`
/// shape (wire-identical to a lost storage CAS), produced before any write.
pub(crate) fn rv_conflict(
    res: &crate::state::Resolved,
    key: &storage::Key,
    name: &str,
    expected: u64,
    have: u64,
) -> Response {
    storage_error(
        storage::StorageError::Conflict {
            key: key.as_path(),
            expected: Some(expected),
            have: Some(have),
        },
        &res.kind,
        name,
    )
    .into_response()
}

/// The `preconditions.uid` mismatch answer (upstream `409 Conflict`, reason
/// `Conflict`, the `Precondition failed: UID in precondition: ...` detail
/// client-go matches on). ZERO writes happened.
pub(crate) fn uid_conflict(
    res: &crate::state::Resolved,
    name: &str,
    expected: &str,
    actual: Option<&str>,
) -> Response {
    crate::error::status_failure(
        StatusCode::CONFLICT,
        "Conflict",
        format!(
            "Operation cannot be fulfilled on {} \"{}\": Precondition failed: UID in \
             precondition: {expected}, UID in object meta: {}",
            res.kind,
            name,
            actual.unwrap_or("")
        ),
    )
}

/// Shorthand for the hard-delete 200 body: the removed object with fresh
/// `resourceVersion` + type meta projected (Q10 wire shape).
pub(crate) struct OkDeleted<'a> {
    pub(crate) value: Value,
    pub(crate) mod_revision: u64,
    pub(crate) api_version: &'a str,
    pub(crate) kind: &'a str,
}

impl OkDeleted<'_> {
    pub(crate) fn response(self) -> Response {
        let mut v = self.value;
        set_resource_version(&mut v, self.mod_revision);
        set_type_meta(&mut v, self.api_version, self.kind);
        (StatusCode::OK, Json(v)).into_response()
    }
}

/// The idempotent / gone answers shared by the delete modes.
pub(crate) fn ok_stored(res: &crate::state::Resolved, entry: storage::StoredEntry) -> DeleteResult {
    (
        OkDeleted {
            value: entry.value,
            mod_revision: entry.mod_revision,
            api_version: &res.api_version,
            kind: &res.kind,
        }
        .response(),
        false,
    )
}

/// A confirmed hard delete: the removed object is the 200 body and the
/// object is gone from storage.
pub(crate) fn ok_gone(res: &crate::state::Resolved, entry: storage::StoredEntry) -> DeleteResult {
    let (response, _) = ok_stored(res, entry);
    (response, true)
}

/// The object vanished under the delete: idempotent `404` (+ gone).
pub(crate) fn gone(res: &crate::state::Resolved, name: &str) -> DeleteResult {
    (
        ApiError::NotFound {
            kind: res.kind.clone(),
            name: name.to_string(),
        }
        .into_response(),
        true,
    )
}

/// The `422 Invalid` for a body whose metadata cannot represent the
/// stamp / marker (fail-open review fix: this used to be a silent no-op).
pub(crate) fn unrepresentable(res: &crate::state::Resolved, message: String) -> DeleteResult {
    (
        ApiError::Invalid {
            kind: res.kind.clone(),
            message,
        }
        .into_response(),
        false,
    )
}

#[cfg(test)]
mod tests {
    use super::{delete_cas_revision, delete_grace_period, dry_run_values, DeleteParams};
    use axum::extract::Query;

    fn parse(query: &str) -> Result<DeleteParams, String> {
        let uri: axum::http::Uri = format!("/api/v1/nodes/x?{query}").parse().unwrap();
        Query::<DeleteParams>::try_from_uri(&uri)
            .map(|Query(p)| p)
            .map_err(|e| e.to_string())
    }

    #[test]
    fn dry_run_accepts_the_single_query_form_kubectl_sends() {
        // Regression: the form deserializer hands `dryRun=All` over as one
        // STRING; a bare `Vec<String>` rejected it at the extractor.
        let p = parse("dryRun=All").expect("dryRun=All parses");
        assert!(dry_run_values(p.dry_run.values()).unwrap());
        let p = parse("dryRun=All&propagationPolicy=Orphan").expect("combined query parses");
        assert!(dry_run_values(p.dry_run.values()).unwrap());
        assert_eq!(p.propagation_policy.as_deref(), Some("Orphan"));
    }

    #[test]
    fn dry_run_absent_or_invalid() {
        let p = parse("propagationPolicy=Orphan").unwrap();
        assert!(!dry_run_values(p.dry_run.values()).unwrap());
        let p = parse("").unwrap();
        assert!(!dry_run_values(p.dry_run.values()).unwrap());
        assert!(dry_run_values(parse("dryRun=all").unwrap().dry_run.values()).is_err());
        assert!(dry_run_values(parse("dryRun=").unwrap().dry_run.values()).is_err());
    }

    #[test]
    fn a_repeated_dry_run_key_is_rejected_at_the_extractor() {
        // Fail-closed: a repeated `?dryRun=` key never reaches the handler
        // (serde's duplicate_field -> axum's plain-text 400), so it can
        // never degrade into a real write.
        assert!(parse("dryRun=All&dryRun=All").is_err());
    }

    #[test]
    fn resource_version_precondition_is_strictly_typed() {
        assert_eq!(delete_cas_revision(&parse("").unwrap()), Ok(None));
        assert_eq!(
            delete_cas_revision(&parse("resourceVersion=").unwrap()),
            Ok(None)
        );
        assert_eq!(
            delete_cas_revision(&parse("resourceVersion=0").unwrap()),
            Ok(Some(0))
        );
        assert_eq!(
            delete_cas_revision(&parse("resourceVersion=42").unwrap()),
            Ok(Some(42))
        );
        assert!(delete_cas_revision(&parse("resourceVersion=x").unwrap()).is_err());
        assert!(delete_cas_revision(&parse("resourceVersion=-1").unwrap()).is_err());
    }

    #[test]
    fn grace_period_seconds_is_strictly_typed_and_bounded() {
        let gp = |q: &str| delete_grace_period(&parse(q).unwrap());
        for (query, want) in [
            ("", None),
            ("gracePeriodSeconds=", None),
            ("gracePeriodSeconds=0", Some(0)),
            ("gracePeriodSeconds=30", Some(30)),
        ] {
            assert_eq!(gp(query), Ok(want), "{query}");
        }
        // The bound is inclusive; one past it is the typed `400` wording.
        let bound = super::MAX_DELETE_GRACE_SECONDS;
        assert_eq!(gp(&format!("gracePeriodSeconds={bound}")), Ok(Some(bound)));
        let over = bound + 1;
        assert_eq!(
            gp(&format!("gracePeriodSeconds={over}")),
            Err(format!(
                "gracePeriodSeconds: Invalid value: {over}: must be no greater than {bound}"
            ))
        );
        for bad in ["x", "-1", "1.5", "1e3", "0x10"] {
            let err = gp(&format!("gracePeriodSeconds={bad}")).unwrap_err();
            assert!(
                err.starts_with("gracePeriodSeconds: Invalid value:"),
                "{bad}: {err}"
            );
        }
        // A repeated key never reaches the handler (fail-closed extractor).
        assert!(parse("gracePeriodSeconds=1&gracePeriodSeconds=2").is_err());
    }
}
