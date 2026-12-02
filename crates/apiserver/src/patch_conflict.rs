//! PATCH optimistic-concurrency retry policy (T1.2c follow-up).
//!
//! Fixes the "merge-patch 并发 409" defect registered in
//! `plans/init-pro/plan/01-api.md`: `do_patch` used to CAS on the revision it
//! had just read and answer the very first conflict with `409`, so a soak
//! hammering `Deployment.spec.replicas` lost the race against controller
//! status writes. Upstream apiserver semantics are the opposite for a patch
//! that carries **no** caller precondition: the request is internally
//! re-read and the same patch re-applied against the newest object, so a
//! concurrent writer's fields survive (Q59 wire compatibility; Q10 JSON-only).
//!
//! Two request classes are distinguished here:
//!
//! * **No `metadata.resourceVersion` precondition** (the common
//!   `kubectl patch` / `PATCH {"spec":{"replicas":N}}` shape): a CAS conflict
//!   is retried by re-reading the live object and replaying the same patch
//!   bytes on it, at most [`MAX_PATCH_CONFLICT_RETRIES`] times; the retry
//!   budget is exhausted -> the original `409 Conflict` is returned.
//! * **Explicit RV precondition** (merge/strategic patch carrying a
//!   non-empty `metadata.resourceVersion`, a json-patch operation on
//!   `/metadata/resourceVersion`, or a server-side-apply content type): the
//!   caller expressed an opinion about the base revision, so its violation is
//!   reported immediately -- never swallowed by a replay. When numeric, the
//!   caller's RV is also enforced as the storage CAS revision (upstream
//!   `BeforeUpdate` parity: a stale RV fails even without a concurrent write).
//!
//! Every attempt starts from a freshly read JSON object, so replaying can
//! never resurrect fields a concurrent writer changed or drop the caller's
//! own patch. Non-conflict storage errors (`NotFound`, `Backend`, ...) are
//! never treated as conflicts.
//!
//! **RV wire type (review fix)**: `metadata.resourceVersion` is a *string*
//! holding a non-negative integer. A non-string JSON value (number, bool,
//! array, object) or a malformed numeric string is rejected with `400
//! Invalid` BEFORE any read or write -- classifying it as "no precondition"
//! would make the replay loop retry and dirty-write the object. A JSON
//! Patch `test /metadata/resourceVersion` is additionally checked against
//! the GET-projected live revision (`mod_revision`), never against the raw
//! storage blob's missing/stale embedded RV.
//!
//! **Shared state machine**: [`replay_patch`] is the single implementation
//! of the read -> project -> test -> apply -> CAS -> replay loop. The
//! main-resource `item::do_patch` and the `nodes/status` subresource both
//! delegate to it (T1.2c parity for the status route); a caller supplies the
//! "apply the patch to this live object" step, so the two routes differ only
//! in what they persist, never in conflict semantics.

use axum::response::{IntoResponse, Response};
use serde_json::Value;
use storage::{Key, StoredEntry};

use crate::error::{storage_error, ApiError};
use crate::state::{set_resource_version, strip_resource_version, AppState};

/// Maximum number of re-read + re-apply retries AFTER the first CAS attempt
/// (i.e. at most `1 + MAX_PATCH_CONFLICT_RETRIES` storage writes per PATCH).
pub(crate) const MAX_PATCH_CONFLICT_RETRIES: usize = 5;

/// A caller `metadata.resourceVersion` the wire type cannot represent.
///
/// Upstream `ObjectMeta.resourceVersion` is a string holding a non-negative
/// integer. Non-string JSON values (number, bool, array, object) and
/// malformed numeric strings are client errors (`400 Invalid`), never "no
/// precondition".
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InvalidRv {
    /// The offending value, rendered as compact JSON for the Status message.
    value: String,
}

impl InvalidRv {
    fn new(value: &Value) -> Self {
        Self {
            value: value.to_string(),
        }
    }

    /// Human-readable cause in the upstream `Invalid value: <v>` shape.
    pub(crate) fn message(&self) -> String {
        format!(
            "metadata.resourceVersion: Invalid value: {}: must be a string holding a \
             non-negative integer",
            self.value
        )
    }
}

/// The caller's JSON-Patch `test /metadata/resourceVersion` assertion.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RvTest {
    /// Assert the GET-projected live revision equals this exact string.
    Value(String),
}

/// Classify one `metadata.resourceVersion` patch value.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RvValue {
    /// No caller precondition (absent, `null`, `""`, `"0"`).
    None,
    /// Explicit, enforceable numeric revision.
    Number(u64),
}

/// The classification of a whole PATCH request body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PatchPrecondition {
    /// `true` when the caller expressed an explicit base-revision opinion
    /// (or the request class owns its own conflict semantics, e.g. SSA).
    has_rv_precondition: bool,
    /// The enforceable numeric revision, when the precondition is numeric
    /// and non-zero (upstream: `"0"` means unconditional).
    explicit_rv: Option<u64>,
    /// JSON-Patch `test /metadata/resourceVersion`, when present.
    rv_test: Option<RvTest>,
}

impl PatchPrecondition {
    /// No caller precondition: replay on CAS conflict.
    const NONE: Self = Self {
        has_rv_precondition: false,
        explicit_rv: None,
        rv_test: None,
    };

    /// Explicit but unenforceable (SSA, `copy`/`move` into the RV path):
    /// never retried, CAS on the revision just read.
    const EXPLICIT_UNENFORCEABLE: Self = Self {
        has_rv_precondition: true,
        explicit_rv: None,
        rv_test: None,
    };

    /// Storage CAS revision for one attempt over a live entry read at
    /// `live_rv`: the caller's RV when it supplied an enforceable one, else
    /// the revision just read.
    pub(crate) fn cas_revision(&self, live_rv: u64) -> Option<u64> {
        Some(self.explicit_rv.unwrap_or(live_rv))
    }

    /// Whether a CAS conflict may be retried by re-reading + replaying.
    pub(crate) fn retries_on_conflict(&self) -> bool {
        !self.has_rv_precondition
    }

    /// Check a JSON-Patch RV `test` against the GET-projected live revision
    /// (`mod_revision`). `Err(())` means the caller's base-revision assertion
    /// is stale: report `409 Conflict` with zero writes, never the `400
    /// TestFailed` the raw storage blob (missing/stale embedded RV) would
    /// produce.
    pub(crate) fn check_rv_test(&self, live_rv: u64) -> Result<(), ()> {
        match &self.rv_test {
            None => Ok(()),
            Some(RvTest::Value(expected)) if expected == &live_rv.to_string() => Ok(()),
            Some(_) => Err(()),
        }
    }
}

/// Merge the classification of a later JSON-Patch operation into the
/// accumulated one: any explicit opinion disables replay, and a `test`
/// assertion is kept for the live-revision precheck.
fn merge_precondition(base: &mut PatchPrecondition, extra: PatchPrecondition) {
    base.has_rv_precondition |= extra.has_rv_precondition;
    if extra.explicit_rv.is_some() {
        base.explicit_rv = extra.explicit_rv;
    }
    if extra.rv_test.is_some() {
        base.rv_test = extra.rv_test;
    }
}

/// Classify a PATCH request body by Content-Type.
pub(crate) fn patch_precondition(
    content_type: &str,
    patch: &[u8],
) -> Result<PatchPrecondition, InvalidRv> {
    // Server-side apply owns its own conflict semantics (field-manager
    // ownership + `force`); it must never ride the merge-patch replay loop.
    if content_type.contains("apply-patch") {
        return Ok(PatchPrecondition::EXPLICIT_UNENFORCEABLE);
    }
    if content_type.contains("json-patch") {
        // Malformed documents fall through: `apply_patch` reports the exact
        // 400 later, so classification never invents an error.
        let Ok(ops) = serde_json::from_slice::<Vec<Value>>(patch) else {
            return Ok(PatchPrecondition::NONE);
        };
        let mut precondition = PatchPrecondition::NONE;
        for op in &ops {
            match op.get("path").and_then(Value::as_str) {
                Some("/metadata/resourceVersion") => {
                    // `remove` clears the field instead of asserting a base
                    // revision, so it carries no precondition.
                    if op.get("op").and_then(Value::as_str) == Some("remove") {
                        continue;
                    }
                    merge_precondition(&mut precondition, json_patch_rv(op)?);
                }
                // A whole-`metadata` add/replace carries the caller's RV
                // inside its value object.
                Some("/metadata") => {
                    let rv = op.get("value").and_then(|v| v.get("resourceVersion"));
                    if let Some(p) = rv_precondition(rv)? {
                        merge_precondition(&mut precondition, p);
                    }
                }
                _ => {}
            }
        }
        return Ok(precondition);
    }
    // Merge / strategic-merge patch: `metadata.resourceVersion` at the top
    // level of the patch document is the caller's precondition.
    let Ok(value) = serde_json::from_slice::<Value>(patch) else {
        return Ok(PatchPrecondition::NONE);
    };
    Ok(rv_precondition(value.pointer("/metadata/resourceVersion"))?
        .unwrap_or(PatchPrecondition::NONE))
}

/// Classify one JSON-Patch operation on `/metadata/resourceVersion`.
fn json_patch_rv(op: &Value) -> Result<PatchPrecondition, InvalidRv> {
    let op_name = op.get("op").and_then(Value::as_str);
    if op_name == Some("test") {
        let value = op
            .get("value")
            .ok_or_else(|| InvalidRv::new(&Value::Null))?;
        let Value::String(s) = value else {
            return Err(InvalidRv::new(value));
        };
        // `""` can never equal a live revision: keep it as a failing
        // assertion (409), not a type error.
        let rv = if s.is_empty() {
            None
        } else {
            Some(s.parse::<u64>().map_err(|_| InvalidRv::new(value))?)
        };
        return Ok(PatchPrecondition {
            has_rv_precondition: true,
            explicit_rv: rv,
            rv_test: Some(RvTest::Value(s.clone())),
        });
    }
    // `copy` / `move` source the RV from another path: explicit, but the
    // value is unknown here (fail-closed: never retried, CAS on read).
    if matches!(op_name, Some("copy") | Some("move")) {
        return Ok(PatchPrecondition::EXPLICIT_UNENFORCEABLE);
    }
    Ok(rv_precondition(op.get("value"))?.unwrap_or(PatchPrecondition::NONE))
}

/// Interpret one `metadata.resourceVersion` patch value (merge/strategic
/// patch, or a whole-`metadata` JSON-Patch replace).
fn rv_precondition(value: Option<&Value>) -> Result<Option<PatchPrecondition>, InvalidRv> {
    let Some(value) = value else {
        return Ok(None);
    };
    let RvValue::Number(rv) = rv_value(value)? else {
        return Ok(None);
    };
    Ok(Some(PatchPrecondition {
        has_rv_precondition: true,
        explicit_rv: Some(rv),
        rv_test: None,
    }))
}

/// Parse one RV wire value.
fn rv_value(value: &Value) -> Result<RvValue, InvalidRv> {
    match value {
        // `null` (RFC 7386 delete) or `""`/`"0"`: no precondition.
        Value::Null => Ok(RvValue::None),
        Value::String(s) if s.is_empty() || s == "0" => Ok(RvValue::None),
        Value::String(s) => s
            .parse::<u64>()
            .map(RvValue::Number)
            .map_err(|_| InvalidRv::new(value)),
        // A non-string RV is a wire-type error, never "no precondition".
        other => Err(InvalidRv::new(other)),
    }
}

/// Run one non-apply PATCH under the optimistic-concurrency replay policy.
///
/// The shared read -> project -> test -> apply -> CAS -> replay state
/// machine (T1.2c): the caller owns what "apply the patch to the live
/// object" means (the main-resource path runs admission on the merged
/// object, the status subresource grafts only `.status` onto the stored
/// object), this loop owns every conflict decision, so the two routes can
/// never drift apart.
///
/// Per attempt: re-GET the live object, project `mod_revision` onto the
/// patch target, precheck a JSON-Patch RV `test` (stale -> `409`, zero
/// writes), let `prepare` build the value to persist, strip the wire-only
/// RV (Q10) and CAS-write. A CAS conflict is replayed only when the request
/// carries no explicit RV precondition and the [`MAX_PATCH_CONFLICT_RETRIES`]
/// budget allows; otherwise the original `409 Conflict` is surfaced. A
/// non-conflict storage error (`NotFound` = deleted mid-replay, `Backend`)
/// keeps its own status code.
///
/// `prepare` receives the projected live object (a clone carrying the GET RV)
/// plus the raw live [`StoredEntry`] (for callers that must preserve parts of
/// the stored object verbatim) and returns the value to persist, or a
/// finished `Response` (400 patch error, 422 admission, ...). `Ok(entry)` is
/// the freshly written entry (the caller projects the response RV).
///
/// Errors are `Box<Response>` (a bare axum `Response` trips
/// `clippy::result_large_err`); `prepare` keeps the ergonomic bare form.
pub(crate) async fn replay_patch<F, Fut>(
    st: &AppState,
    key: &Key,
    kind: &str,
    name: &str,
    content_type: &str,
    patch: &[u8],
    mut prepare: F,
) -> Result<StoredEntry, Box<Response>>
where
    F: FnMut(Value, StoredEntry) -> Fut,
    Fut: std::future::Future<Output = Result<Value, Response>>,
{
    // A non-string / malformed RV is a `400 Invalid` BEFORE any read or
    // write -- classifying it as "no precondition" would retry and
    // dirty-write (review fix).
    let precondition = match patch_precondition(content_type, patch) {
        Ok(p) => p,
        Err(invalid) => {
            let error = ApiError::InvalidValue {
                kind: kind.to_string(),
                name: name.to_string(),
                message: invalid.message(),
            };
            return Err(Box::new(error.into_response()));
        }
    };
    let mut retries_left = if precondition.retries_on_conflict() {
        MAX_PATCH_CONFLICT_RETRIES
    } else {
        0
    };
    loop {
        let current = match st.store.get(key).await {
            Ok(Some(entry)) => entry,
            Ok(None) => {
                let error = ApiError::NotFound {
                    kind: kind.to_string(),
                    name: name.to_string(),
                };
                return Err(Box::new(error.into_response()));
            }
            Err(e) => return Err(Box::new(storage_error(e, kind, name).into_response())),
        };
        // Explicit caller RV -> that revision is the CAS precondition;
        // otherwise CAS on the revision just read (retryable on conflict).
        let if_revision = precondition.cas_revision(current.mod_revision);
        // The wire RV is a projection of `mod_revision` (Q10): project it
        // onto the patch target so a JSON-Patch `test
        // /metadata/resourceVersion` compares against the revision a GET
        // would return, never the raw blob's missing/stale embedded RV.
        let mut merged = current.value.clone();
        set_resource_version(&mut merged, current.mod_revision);
        // A JSON-Patch RV `test` is an explicit base-revision assertion: a
        // stale value is a 409 Conflict with ZERO writes (never the 400
        // `TestFailed` the raw storage blob would produce).
        if precondition.check_rv_test(current.mod_revision).is_err() {
            let error = ApiError::Conflict {
                kind: kind.to_string(),
                name: name.to_string(),
            };
            return Err(Box::new(error.into_response()));
        }
        let mut value = prepare(merged, current).await.map_err(Box::new)?;
        // The RV is wire-only (a projection of `mod_revision`, Q10): the
        // patched object carries either the GET projection or the caller's
        // precondition, and persisting it would leave a stale RV in the raw
        // blob. Strip it before the raw write; the response re-projects the
        // fresh revision.
        strip_resource_version(&mut value);
        match st.store.update(key, value, if_revision).await {
            Ok(entry) => return Ok(entry),
            Err(e @ storage::StorageError::Conflict { .. }) => {
                if retries_left == 0 {
                    // Bounded budget exhausted (or an explicit RV
                    // precondition): surface the original 409, never a
                    // different error.
                    return Err(Box::new(storage_error(e, kind, name).into_response()));
                }
                retries_left -= 1;
                tracing::debug!(
                    key = %key.as_path(),
                    remaining = retries_left,
                    "PATCH CAS conflict: re-reading the latest object and replaying the patch"
                );
            }
            // NotFound (deleted between the read and the write) and backend
            // errors are NOT conflicts: they keep their own status codes.
            Err(e) => return Err(Box::new(storage_error(e, kind, name).into_response())),
        }
    }
}
