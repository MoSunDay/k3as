//! Agent status write-back with UID + resourceVersion fencing (TODO
//! **T7.1** Phase B / B1, Q37; T7.7 review hardening, Q63). Split out of
//! [`crate::agent_exec`] (file-size cap): the write-if-changed dedupe, the
//! outcome type and the fenced PATCH live here; `agent_exec` re-exports
//! them so every caller keeps the `crate::agent_exec::{...}` paths.
//!
//! Every asynchronous status write (Running, terminal, Pending/Restarted
//! reset, RunnerMissing) is built from a record observed SOME time ago, so
//! two stale-record hazards are closed here (Q35/Q37 review):
//!
//! 1. **Recreated object** (delete + re-create under the same name => a
//!    new `metadata.uid`): the write re-reads the live object and refuses
//!    to patch it unless `metadata.uid` still matches the record
//!    ([`objs::same_instance`]). A 404 on the re-read is `Gone` as well.
//! 2. **Lost update between read and write**: the PATCH carries the live
//!    `metadata.resourceVersion` as the CAS precondition (apiserver
//!    semantics: stale RV => `409`, zero writes). A `409` is re-read and
//!    replayed -- revalidating the uid EVERY round, bounded by
//!    [`MAX_CAS_ROUNDS`] -- so a terminal write racing a reset wins and a
//!    different uid is never replayed onto.
//!
//! The patch is a STRATEGIC merge (`application/strategic-merge-patch+json`):
//! `status/conditions` merges by `type`, so the runner-owned `Ready`
//! condition is upserted in place while the scheduler's `Scheduled` (and
//! any other condition) survives. The dedupe cache holds the LOGICAL body
//! only (never the per-write RV) and is confirmed only by an accepted
//! PATCH, so a rejection or a transport failure stays retryable.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::Value;
use tokio::sync::Mutex;

use crate::agent_objects as objs;
use crate::http::HttpJson;

/// Last confirmed merge-patch body per object instance
/// (`namespace/name#uid`, see [`dedupe_id`]); shared by the run loop
/// ([`crate::agents`]) and every execution attempt.
pub type Written = Arc<Mutex<BTreeMap<String, Value>>>;

/// Object-identity helper shared by the write-if-changed cache and the
/// `RunnerMissing` reported-set: `namespace/name` PLUS the object uid,
/// so a recreated same-name Agent (new uid, e.g. the F4 repro) is never
/// deduped against its predecessor's last body (or reported condition)
/// and silently left Pending without status.
pub(crate) fn dedupe_id(view: &objs::AgentView) -> String {
    format!("{}#{}", view.key, view.uid)
}

/// The last body the apiserver ACCEPTED for this object instance, if any.
pub(crate) async fn last_confirmed_body(
    written: &Written,
    view: &objs::AgentView,
) -> Option<Value> {
    written.lock().await.get(&dedupe_id(view)).cloned()
}

/// Forget a confirmed-body claim that a FRESH attempt proves stale (the
/// attempt-side twin of `agents::forget_reset_claim`). The run loop starts
/// an attempt only after observing `Pending`, and status bodies are
/// deterministic (`agent_objects::status_patch`), so a cached NON-Pending
/// body -- a previous attempt's `Running` echo after a user reset, or a
/// terminal body of a cancelled attempt that never got to write it -- can
/// no longer describe the live object. Left in place it answers
/// [`PatchOutcome::Deduped`] BEFORE any GET and silences the first write
/// of the new attempt: an early `EmptyPrompt` verdict is then treated as
/// terminal (`backoff.remove`) and re-attempted every scan, and the
/// `Running` gate is "confirmed" while the live object still reads
/// Pending. `Pending` claims are KEPT: the hardened branch legitimately
/// re-emits Pending (`SandboxUnavailable` / `SandboxRequired`) and that
/// echo is still the live status. Pure w.r.t. the cache: nothing else is
/// touched, and the next write is a real fenced PATCH.
pub(crate) async fn forget_non_pending_claim(written: &Written, view: &objs::AgentView) {
    let mut cache = written.lock().await;
    let id = dedupe_id(view);
    if cache
        .get(&id)
        .is_some_and(|body| objs::phase_of(body) != objs::PHASE_PENDING)
    {
        tracing::debug!(target: "init-pro", agent = %view.key,
            "stale non-Pending status claim forgotten at attempt start");
        cache.remove(&id);
    }
}

/// What one write-if-changed status PATCH did. The dedupe cache
/// (`Written`) is confirmed ONLY by an accepted PATCH: a rejection or a
/// transport failure leaves the key untouched, so the next call with the
/// same body really sends it again instead of being silenced forever.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatchOutcome {
    /// The PATCH was accepted (2xx); the body is now the confirmed
    /// last-written status of this object instance.
    Applied,
    /// An identical body was already confirmed for this object instance
    /// (`namespace/name#uid`); nothing was sent.
    Deduped,
    /// The PATCH was rejected (non-2xx, conflicts included after the
    /// bounded replay) or the transport failed. The dedupe cache was NOT
    /// updated: the same body is retried next call.
    Failed,
    /// Nothing to patch: the live object is gone (404), was recreated
    /// under ANOTHER uid, or no longer is in the state this write targets.
    /// Never written, never cached; a later call with a fresh record
    /// starts over.
    Gone,
}

impl PatchOutcome {
    /// `true` when the object's status is known to carry this body: the
    /// PATCH was accepted now or an identical one was accepted before.
    pub fn is_confirmed(&self) -> bool {
        matches!(*self, PatchOutcome::Applied | PatchOutcome::Deduped)
    }
}

/// Bounded re-GET + replay budget after a CAS conflict: each round
/// re-reads the live object and revalidates the uid before replaying.
pub(crate) const MAX_CAS_ROUNDS: usize = 3;

/// merge-patch the Agent status, write-if-changed, UID + RV fenced (see
/// the module docs). 404 / recreated / rejected outcomes are logged and
/// NOT retried here beyond the bounded conflict replay (a later scan with
/// a fresh record retries); the cache is write-after-success.
pub async fn patch_if_changed(
    client: &HttpJson,
    written: &Written,
    view: &objs::AgentView,
    body: &Value,
) -> PatchOutcome {
    patch_if_changed_when(client, written, view, body, |_| true).await
}

/// [`patch_if_changed`] with a live-state precondition: `accept` sees the
/// freshly re-read object (uid already validated) right before the fenced
/// PATCH; `false` abandons the write as [`PatchOutcome::Gone`] -- the
/// orphan reset uses it to yield to a terminal phase it raced with.
pub(crate) async fn patch_if_changed_when(
    client: &HttpJson,
    written: &Written,
    view: &objs::AgentView,
    body: &Value,
    accept: impl Fn(&Value) -> bool,
) -> PatchOutcome {
    let id = dedupe_id(view);
    if written.lock().await.get(&id) == Some(body) {
        return PatchOutcome::Deduped;
    }
    let outcome = fenced_patch(client, view, body, &accept).await;
    if outcome == PatchOutcome::Applied {
        // Confirm the dedupe ONLY after the write was accepted: a failed
        // attempt keeps the body retryable on the next call. The LOGICAL
        // body is cached (no RV), so a status-identical write stays deduped
        // across unrelated RV bumps.
        written.lock().await.insert(id, body.clone());
    }
    outcome
}

/// The fenced write loop: re-GET -> uid check -> `accept` -> RV-CAS
/// strategic PATCH; a `409` re-reads and replays (bounded), everything
/// else settles the outcome immediately.
async fn fenced_patch(
    client: &HttpJson,
    view: &objs::AgentView,
    body: &Value,
    accept: &impl Fn(&Value) -> bool,
) -> PatchOutcome {
    let path = format!(
        "/apis/init-pro.io/v1/namespaces/{ns}/agents/{name}",
        ns = view.namespace,
        name = view.name
    );
    for round in 0..MAX_CAS_ROUNDS {
        let live = match client.get_json(&path).await {
            Ok((200, live)) => live,
            Ok((404, _)) => {
                tracing::debug!(target: "init-pro", agent = %view.key, "agent gone before status patch");
                return PatchOutcome::Gone;
            }
            Ok((code, _)) => {
                tracing::warn!(target: "init-pro", agent = %view.key, code, "agent GET before status patch rejected");
                return PatchOutcome::Failed;
            }
            Err(e) => {
                tracing::warn!(target: "init-pro", agent = %view.key, error = %e, "agent GET before status patch failed");
                return PatchOutcome::Failed;
            }
        };
        if !objs::same_instance(view, &live) {
            tracing::warn!(target: "init-pro", agent = %view.key, uid = %view.uid,
                live_uid = objs::object_uid(&live).unwrap_or(""),
                "agent status patch skipped: object recreated under another uid");
            return PatchOutcome::Gone;
        }
        if !accept(&live) {
            return PatchOutcome::Gone;
        }
        let wire = objs::fenced_body(body, objs::resource_version(&live));
        match client.patch_json_strategic(&path, &wire).await {
            Ok((code, _)) if (200..300).contains(&code) => return PatchOutcome::Applied,
            Ok((409, _)) if round + 1 < MAX_CAS_ROUNDS => {
                tracing::debug!(target: "init-pro", agent = %view.key, round,
                    "agent status patch conflicted: re-reading and revalidating");
            }
            Ok((404, _)) => {
                tracing::debug!(target: "init-pro", agent = %view.key, "agent deleted before status patch landed");
                return PatchOutcome::Gone;
            }
            Ok((code, _)) => {
                tracing::warn!(target: "init-pro", agent = %view.key, code, "agent status patch rejected");
                return PatchOutcome::Failed;
            }
            Err(e) => {
                tracing::warn!(target: "init-pro", agent = %view.key, error = %e, "agent status patch failed");
                return PatchOutcome::Failed;
            }
        }
    }
    tracing::warn!(target: "init-pro", agent = %view.key, rounds = MAX_CAS_ROUNDS,
        "agent status patch kept conflicting; retrying on a later scan");
    PatchOutcome::Failed
}

/// A `Ready=False` condition (every runner-owned failure shape).
pub fn fail_cond(reason: &str, message: &str) -> Value {
    objs::condition(objs::COND_READY, "False", reason, message)
}

/// The `RunnerMissing` message (Q37), shared by the run-loop gate
/// (`agents::report_missing_runner`) and the legacy spawn -- one wording,
/// two sites, no drift (Q63 review).
pub(crate) const RUNNER_MISSING_MSG: &str =
    "no opencoder runner binary staged; set INIT_PRO_AGENT_RUNNER_BIN or embed it (Q37)";

#[cfg(test)] // fake-HTTP fencing regressions (conditions / uid / RV / reset)
#[path = "agent_status_tests.rs"]
mod tests;

#[cfg(test)] // the deterministic fake apiserver (shared with `agents.rs`)
#[path = "agent_status_fake.rs"]
pub(crate) mod fake;
