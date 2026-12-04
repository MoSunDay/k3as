//! REST per-item DELETE (TODO **T3.1b**, decision **Q20**) -- the shared
//! `do_delete` logic the axum wrappers in [`crate::item_http`] delegate to.
//! The finalizer-completion sweep the PUT/PATCH/apply write path runs lives
//! with its caller (`item::finalize_if_complete`). Split out of
//! `item.rs` for the file-size cap (the `item_http.rs` precedent); the
//! Orphan propagation marker plumbing lives in [`crate::item_orphan`], the
//! pure soft-delete stamp / Orphan-marker projection and the `?dryRun=All`
//! reply in [`crate::item_delete_projection`], and the request-parameter
//! parsing + wire reply projections (the [`DeleteOutcome`] vocabulary
//! included) in [`crate::item_delete_reply`].
//!
//! Route: `DELETE /<collection>/<name>` -> delete (honours `?resourceVersion=`
//! CAS and the `v1.DeleteOptions` request body merged with the query by
//! [`crate::item_delete_options`]: `preconditions.uid` is checked against the
//! object just read -- a mismatch is a `409` with ZERO writes; a malformed RV
//! or body is a `400 Invalid` before any read/write, never an unconditional
//! delete; `?dryRun=All` (query or body) projects the answer with ZERO
//! writes); finalizer-gated soft delete + `propagationPolicy=Orphan`
//! (T3.1b, Q20).
//!
//! **A8 (T4.5 / Q65)**: a Node's reverse-relay tunnel state is forgotten
//! ONLY after a delete confirmed the object gone -- soft, failed and
//! aborted deletes keep it (see [`forget_node_tunnel`]).
//!
//! **Second-round review (P2)**: a DELETE without a caller RV never issues
//! an unconditional storage `delete(key, None)`. Every attempt starts from
//! a FRESH read whose revision is the CAS revision of the write (soft stamp
//! / marker strip / hard delete); a lost CAS (a concurrent finalizer write,
//! a stale-marker race, ...) re-reads and re-decides the delete MODE on the
//! newest object, bounded by [`MAX_DELETE_RETRIES`]. An explicit caller RV
//! keeps the upstream contract: it is checked against the live revision
//! first (stale -> `409`, zero writes) and any later CAS loss is an
//! immediate `409` (no replay on a revision the caller never saw). An
//! exhausted budget is a `409 Conflict`. The Orphan marker requested for a
//! finalizer-gated object is persisted WITH the soft-delete stamp so the
//! later finalizer-completion delete (any writer) carries it; the marker /
//! stamp writes fail closed (422/500, never a silent no-op success) and are
//! verified after the write.
//!
//! **Third-round review (P2/P3)**: `?dryRun=All` projects through the SAME
//! decision + fail-closed validation as the real modes ([`soft_delete_projection`]
//! is shared with the stamp write), so an unrepresentable stamp / Orphan
//! marker answers the identical `422 Invalid` with zero writes instead of
//! a `200` the real delete could never produce. `v1.DeleteOptions.
//! gracePeriodSeconds` (body + query, merged like the other options) is
//! strictly typed and bounded (`400 Invalid` on a string / float / negative /
//! over-bound value) and then ACCEPTED BUT NOT ACTED ON -- this server has
//! no graceful-termination timing (a recorded Q59 supported-subset
//! narrowing, see [`crate::item_delete_reply::MAX_DELETE_GRACE_SECONDS`]).

use axum::response::{IntoResponse, Response};

use crate::deletion::{stamp_of, Stamp};
use crate::error::{storage_error, ApiError};
use crate::item::has_finalizers;
use crate::item_delete_options::{self, DeleteOptions};
// The pure soft-delete stamp / Orphan-marker projection and the
// `?dryRun=All` reply (file-size cap; the `item_delete_reply.rs` precedent).
use crate::item_delete_projection::{dry_run_response, soft_delete_projection};
use crate::item_delete_reply::{
    dry_run_values, gone, ok_gone, ok_stored, rv_conflict, uid_conflict, unrepresentable,
    DeleteOutcome, DeleteParams,
};
use crate::item_orphan::{has_orphan_marker, orphan_delete, strip_marker, StripOutcome};
use crate::state::{item_key, resolve, AppState, Loc};

/// Bounded fresh-read attempts for a DELETE without a caller RV (one
/// initial attempt + retries after a concurrent write won a CAS).
const MAX_DELETE_RETRIES: usize = 3;

/// Finalizer-gated DELETE (TODO **T3.1b**, decision **Q20**):
///
/// 1. read-first: the live body decides the delete mode (absent -> `404`,
///    idempotent -- and a Node's tunnel state is dropped, the object is
///    confirmed gone);
/// 2. a caller `?resourceVersion=` is enforced against the revision just
///    read BEFORE any mode runs: a stale RV is the storage-shaped `409`
///    Conflict with ZERO writes;
/// 3. `?dryRun=All` answers with the projected body and ZERO writes;
/// 4. `metadata.finalizers` non-empty -> soft delete: stamp
///    `metadata.deletionTimestamp` (idempotent: an already-stamped object
///    is returned unchanged -- plus the Orphan marker when requested and
///    not yet persisted); the object stays until a writer empties the
///    finalizers (see `item::finalize_if_complete`);
/// 5. `propagationPolicy=Orphan` -> CAS-update the
///    `init-pro.io/deletion-propagation` annotation in, then hard delete so
///    the emitted DELETE event carries the marker the GC reads; a failed
///    hard delete ROLLS THE MARKER BACK (CAS) so a later default DELETE can
///    never inherit Orphan propagation;
/// 6. otherwise -> hard delete (`Background`; `Foreground` is simplified to
///    `Background` in v1 -- foreground finalizers are not modeled, Q20). A
///    stale Orphan marker left on the live object is stripped first.
///
/// Every write is a CAS on the revision of the read that decided the mode;
/// a lost CAS is replayed from a fresh read ([`DeleteOutcome::Retry`]).
///
/// Node tunnel state (`forget_node_tunnel`) is dropped ONLY after a delete
/// confirmed the object gone: a failed/soft delete keeps the Node (and its
/// reverse-relay credential) alive.
///
/// For finalizer-less objects the wire behavior is byte-identical to the
/// pre-T3.1b path (golden G10/G11).
pub(crate) async fn do_delete(
    st: &AppState,
    loc: &Loc,
    name: &str,
    params: &DeleteParams,
    body: &[u8],
) -> Response {
    let res = match resolve(&st.registry, &loc.group, &loc.version, &loc.resource) {
        Some(r) => r,
        None => return ApiError::NotFoundResource.into_response(),
    };
    if res.scope.is_namespaced() != loc.namespace.is_some() {
        return ApiError::NotFoundResource.into_response();
    }
    let key = item_key(loc, &res, name);
    // The query string and an optional `v1.DeleteOptions` body are merged
    // first: a malformed `?resourceVersion=` / `?dryRun=` / body is a
    // `400 Invalid` before any read or write (never a silent unconditional
    // delete -- review fix). An empty body is fully compatible.
    let invalid_value = |message: String| {
        ApiError::InvalidValue {
            kind: res.kind.clone(),
            name: name.to_string(),
            message,
        }
        .into_response()
    };
    let DeleteOptions {
        uid: precondition_uid,
        resource_version: cas_revision,
        propagation_policy,
        dry_run: dry_run_values_raw,
        grace_period_seconds,
    } = match item_delete_options::merge(params, body) {
        Ok(options) => options,
        Err(message) => return invalid_value(message),
    };
    let dry_run = match dry_run_values(&dry_run_values_raw) {
        Ok(flag) => flag,
        Err(message) => return invalid_value(message),
    };
    // `v1.DeleteOptions.gracePeriodSeconds` (body + query) was strictly
    // typed and bounded by the merge above (`400 Invalid` otherwise). It is
    // then ACCEPTED BUT NOT ACTED ON: this server has no graceful-termination
    // timing (a hard delete is immediate, a soft delete waits on
    // finalizers), so the value only reaches the log (Q59 supported-subset
    // narrowing -- never a silently ignored malformed value).
    if let Some(seconds) = grace_period_seconds {
        tracing::debug!(
            key = %key.as_path(),
            grace_period_seconds = seconds,
            "delete grace period accepted; no graceful-termination timing on this server"
        );
    }
    let orphan = propagation_policy.as_deref() == Some("Orphan");

    for attempt in 0..=MAX_DELETE_RETRIES {
        // Fresh read per attempt: the live body decides the delete mode and
        // its revision is the CAS revision of the write (P2 review fix: a
        // no-RV delete used to pass `None` straight to storage).
        let current = match st.store.get(&key).await {
            Ok(Some(entry)) => entry,
            Ok(None) => {
                // Confirmed gone: the delete is idempotent (404) and a
                // Node's tunnel state dies with the object -- except under
                // dry-run, which has no side effect at all.
                if !dry_run {
                    forget_node_tunnel(st, &res, name);
                }
                return ApiError::NotFound {
                    kind: res.kind.clone(),
                    name: name.to_string(),
                }
                .into_response();
            }
            Err(e) => return storage_error(e, &res.kind, name).into_response(),
        };
        // A caller `?resourceVersion=` is checked against the revision just
        // read BEFORE any mode runs: a stale RV is the storage-shaped `409`
        // Conflict with ZERO writes for every delete mode (soft / orphan /
        // plain). The storage CAS on each write stays as the race backstop
        // for a concurrent update between this read and the write.
        if let Some(expected) = cas_revision {
            if expected != current.mod_revision {
                return rv_conflict(&res, &key, name, expected, current.mod_revision);
            }
        }
        // `preconditions.uid` (v1.DeleteOptions body): the delete must never
        // land on a recreated incarnation of the same name. Checked against
        // the object just read, BEFORE any mode runs: a mismatch is the
        // upstream `409 Conflict` with ZERO writes (the storage CAS stays as
        // the race backstop for a delete+recreate between read and write).
        if let Some(expected) = &precondition_uid {
            let actual = crate::deletion::object_uid(&current.value);
            if actual != Some(expected.as_str()) {
                return uid_conflict(&res, name, expected, actual);
            }
        }
        if dry_run {
            return dry_run_response(&res, &current, orphan);
        }
        let outcome = if has_finalizers(&current.value) {
            soft_delete(st, &res, &key, current, cas_revision, name, orphan).await
        } else if orphan {
            orphan_delete(st, &res, &key, current, cas_revision, name).await
        } else {
            plain_delete(st, &res, &key, current, cas_revision, name).await
        };
        match outcome {
            DeleteOutcome::Done((response, hard_deleted)) => {
                if hard_deleted {
                    forget_node_tunnel(st, &res, name);
                }
                return response;
            }
            DeleteOutcome::Retry => {
                // An explicit precondition keeps the upstream contract: a CAS
                // loss after the matched read is an immediate `409` (never a
                // replay on a revision the caller never saw).
                if cas_revision.is_some() {
                    return ApiError::Conflict {
                        kind: res.kind.clone(),
                        name: name.to_string(),
                    }
                    .into_response();
                }
                tracing::debug!(
                    key = %key.as_path(),
                    attempt,
                    "delete lost a CAS race; re-reading and re-deciding the mode"
                );
            }
        }
    }
    tracing::debug!(
        key = %key.as_path(),
        "delete retry budget exhausted without an unconditional write"
    );
    ApiError::Conflict {
        kind: res.kind.clone(),
        name: name.to_string(),
    }
    .into_response()
}

/// A8 (T4.5 / Q65): a Node that leaves the API takes its reverse-relay
/// tunnel state with it -- `parkToken` and generation die with the object,
/// so a decommissioned node can neither re-park with a stale credential nor
/// keep an entry alive for the life of the process.
pub(crate) fn forget_node_tunnel(st: &AppState, res: &crate::state::Resolved, name: &str) {
    if res.kind == "Node" {
        st.tunnels.forget(name);
    }
}

// ---------------------------------------------------------------------------
// Soft delete (T3.1b, Q20)
// ---------------------------------------------------------------------------

/// Soft delete: stamp `metadata.deletionTimestamp` (first DELETE only; a
/// repeat DELETE returns the stored body unchanged -- idempotent, upstream
/// parity) and, when the caller asked for `?propagationPolicy=Orphan`, the
/// propagation marker in the SAME CAS write (P2 review fix: the terminal
/// delete a finalizer completion performs later must carry the marker the
/// GC reads; an already-stamped object gets the marker back-filled safely).
///
/// Both fields fail closed: a body whose `metadata` / `annotations` cannot
/// hold the field is a `422 Invalid` (never a silent no-op success), and the
/// persisted blob is verified after the write -- a lost field rolls the
/// write back and answers `500`. The write is a CAS on the caller's RV (when
/// present) or the revision just read; a lost race is a [`DeleteOutcome::Retry`].
async fn soft_delete(
    st: &AppState,
    res: &crate::state::Resolved,
    key: &storage::Key,
    current: storage::StoredEntry,
    cas_revision: Option<u64>,
    name: &str,
    orphan: bool,
) -> DeleteOutcome {
    // Shared with the `?dryRun=All` projection so both answer the same
    // body / the same fail-closed `422` (third-round review).
    let body = match soft_delete_projection(&current.value, orphan) {
        Ok(Some(body)) => body,
        Ok(None) => return DeleteOutcome::Done(ok_stored(res, current)),
        Err(message) => return DeleteOutcome::Done(unrepresentable(res, message)),
    };
    let if_revision = Some(cas_revision.unwrap_or(current.mod_revision));
    let written = match st.store.update(key, body, if_revision).await {
        Ok(entry) => entry,
        // Vanished between the read and the write: gone, idempotent 404.
        Err(e @ storage::StorageError::NotFound { .. }) => {
            return DeleteOutcome::Done((storage_error(e, &res.kind, name).into_response(), true));
        }
        Err(storage::StorageError::Conflict { .. }) => return DeleteOutcome::Retry,
        Err(e) => {
            return DeleteOutcome::Done((storage_error(e, &res.kind, name).into_response(), false));
        }
    };
    // Post-write verification (fail-closed): the persisted blob must carry
    // the stamp and the marker must MATCH the request (present when Orphan
    // was requested, absent on a cascade that had to strip a stale one) --
    // a backend that dropped either must not be reported as a successful
    // soft delete.
    let persisted = matches!(stamp_of(&written.value), Stamp::Stamped(_))
        && has_orphan_marker(&written.value) == orphan;
    if !persisted {
        tracing::error!(
            key = %key.as_path(),
            "soft delete write lost its deletionTimestamp/propagation marker; rolling back"
        );
        let _ = st
            .store
            .update(key, current.value, Some(written.mod_revision))
            .await;
        return DeleteOutcome::Done((
            ApiError::Internal(
                "the soft delete could not persist metadata.deletionTimestamp; the write was \
                 rolled back, retry the delete"
                    .into(),
            )
            .into_response(),
            false,
        ));
    }
    DeleteOutcome::Done(ok_stored(res, written))
}

/// Plain (Background) hard delete. A stale Orphan marker on the live object
/// -- left behind only by a failed [`crate::item_orphan::orphan_delete`] whose rollback also
/// failed -- is stripped first (CAS), so this DELETE's event can never make
/// the GC orphan the dependents of a delete the caller did not request as
/// Orphan. Stripping fails closed: the delete is not attempted.
///
/// The delete is ALWAYS a CAS -- the caller's RV, else the revision of the
/// read (or of the strip write) that decided the mode. NEVER `None`: an
/// unconditional delete could remove a NEWER revision a concurrent writer
/// just produced (e.g. a finalizer it added, which must gate the delete);
/// a lost race is a [`DeleteOutcome::Retry`] so the mode is re-decided.
async fn plain_delete(
    st: &AppState,
    res: &crate::state::Resolved,
    key: &storage::Key,
    current: storage::StoredEntry,
    cas_revision: Option<u64>,
    name: &str,
) -> DeleteOutcome {
    let delete_revision = if has_orphan_marker(&current.value) {
        // The strip write enforces the caller's RV (when present); the
        // following delete must CAS on the fresh revision it produced.
        match strip_marker(st, res, key, current, cas_revision, name).await {
            StripOutcome::Stripped(entry) => Some(entry.mod_revision),
            StripOutcome::Done(result) => return DeleteOutcome::Done(result),
            StripOutcome::Retry => return DeleteOutcome::Retry,
        }
    } else {
        Some(cas_revision.unwrap_or(current.mod_revision))
    };
    match st.store.delete(key, delete_revision).await {
        Ok(Some(deleted)) => DeleteOutcome::Done(ok_gone(res, deleted)),
        Ok(None) => DeleteOutcome::Done(gone(res, name)),
        Err(storage::StorageError::Conflict { .. }) => DeleteOutcome::Retry,
        Err(e) => DeleteOutcome::Done((storage_error(e, &res.kind, name).into_response(), false)),
    }
}
