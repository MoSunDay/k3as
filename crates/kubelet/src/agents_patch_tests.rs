//! Regression for the Agent status write-back dedupe (T7.1 Phase B, Q37)
//! at the run-loop level, over the deterministic fake apiserver of
//! `agent_exec::status::fake` (one live object, real strategic merge, RV
//! precondition -> 409). The write-if-changed cache is confirmed ONLY by an
//! accepted PATCH: a rejected write (5xx) or a transport failure leaves
//! the SAME body retryable, `RunnerMissing` is marked reported only after
//! a confirmed write, the dedupe stays uid-scoped (a re-created instance
//! writes again), and the uid-scoped caches are pruned with the desired
//! map. The write-level fences themselves are covered in
//! `agent_exec::status::tests`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::sync::Mutex;

use super::*;
use crate::agent_exec::status::fake::{fake_agent_api, Inject, Live};
use crate::agent_exec::{dedupe_id, fail_cond, PatchOutcome, Written};
use crate::agent_objects as objs;

fn view(uid: &str) -> objs::AgentView {
    objs::AgentView {
        key: "default/ag-1".to_string(),
        uid: uid.to_string(),
        name: "ag-1".to_string(),
        namespace: "default".to_string(),
        node_name: Some("node-1".to_string()),
        phase: objs::PHASE_PENDING.to_string(),
        prompt: "do it".to_string(),
        model: None,
        agent: None,
    }
}

fn pending_body(reason: &str) -> Value {
    objs::status_patch(objs::PHASE_PENDING, &[fail_cond(reason, "x")])
}

async fn fake(uid: &str) -> crate::agent_exec::status::fake::FakeAgentApi {
    fake_agent_api(Live {
        object: Some(Live::agent("ag-1", uid, objs::PHASE_PENDING)),
        rv: 7,
        ..Live::default()
    })
    .await
}

/// THE regression: two rejected PATCHes (503, then a dropped connection)
/// must not poison the dedupe cache. The third call with the SAME body is
/// really sent and succeeds; only that confirmed body is deduped
/// afterwards -- no fourth request.
#[tokio::test]
async fn failed_patch_is_resent_until_a_success_confirms_dedupe() {
    let api = fake("uid-1").await;
    api.inject(Inject::Reject(503)).await;
    api.inject(Inject::Close).await;
    let written: Written = Arc::new(Mutex::new(BTreeMap::new()));
    let ag = view("uid-1");
    let body = pending_body("RunnerMissing");

    assert_eq!(
        patch_if_changed(&api.client(), &written, &ag, &body).await,
        PatchOutcome::Failed
    );
    assert_eq!(
        api.live().await.patches.len(),
        1,
        "the first PATCH was sent"
    );
    assert_eq!(
        patch_if_changed(&api.client(), &written, &ag, &body).await,
        PatchOutcome::Failed
    );
    assert_eq!(
        api.live().await.patches.len(),
        2,
        "the same body must be resent after a failure"
    );
    assert_eq!(
        patch_if_changed(&api.client(), &written, &ag, &body).await,
        PatchOutcome::Applied
    );
    assert_eq!(
        api.live().await.patches.len(),
        3,
        "the third PATCH was sent"
    );
    assert_eq!(
        patch_if_changed(&api.client(), &written, &ag, &body).await,
        PatchOutcome::Deduped
    );
    assert_eq!(
        api.live().await.patches.len(),
        3,
        "a confirmed body is deduped: no fourth request"
    );
}

/// The dedupe stays uid-scoped AND the write stays uid-fenced: the same
/// body is sent again for a re-created instance -- once it is the live
/// one; a record whose instance is not live any more writes nothing.
#[tokio::test]
async fn dedupe_stays_uid_scoped() {
    let api = fake("uid-1").await;
    let written: Written = Arc::new(Mutex::new(BTreeMap::new()));
    let body = pending_body("RunnerMissing");

    assert_eq!(
        patch_if_changed(&api.client(), &written, &view("uid-1"), &body).await,
        PatchOutcome::Applied
    );
    assert_eq!(
        patch_if_changed(&api.client(), &written, &view("uid-1"), &body).await,
        PatchOutcome::Deduped
    );
    // The object is deleted (and re-created further down): the old record
    // is never patched, never cached.
    api.replace(None).await;
    assert_eq!(
        patch_if_changed(
            &api.client(),
            &written,
            &view("uid-1"),
            &pending_body("Other")
        )
        .await,
        PatchOutcome::Gone,
        "the view still says uid-1 but the object was deleted meanwhile"
    );
    assert_eq!(
        patch_if_changed(&api.client(), &written, &view("uid-2"), &body).await,
        PatchOutcome::Gone,
        "uid-2 is not live yet either"
    );
    api.replace(Some(Live::agent("ag-1", "uid-2", objs::PHASE_PENDING)))
        .await;
    assert_eq!(
        patch_if_changed(&api.client(), &written, &view("uid-2"), &body).await,
        PatchOutcome::Applied,
        "a new object instance writes again"
    );
    let live = api.live().await;
    assert_eq!(live.patches.len(), 2);
    assert_eq!(
        objs::object_uid(live.object.as_ref().unwrap()),
        Some("uid-2")
    );
}

/// `RunnerMissing` is marked reported ONLY after the PATCH was accepted (or
/// an identical body was already confirmed): a failed write stays
/// reportable, so the next scan retries instead of never reporting again.
#[tokio::test]
async fn runner_missing_is_reported_only_after_a_confirmed_write() {
    let api = fake("uid-1").await;
    api.inject(Inject::Reject(503)).await;
    let written: Written = Arc::new(Mutex::new(BTreeMap::new()));
    let reported = Arc::new(Mutex::new(BTreeSet::new()));
    let ag = view("uid-1");
    let id = dedupe_id(&ag);

    report_missing_runner(&api.client(), &written, &reported, &ag).await;
    assert!(
        !reported.lock().await.contains(&id),
        "a failed PATCH must not mark RunnerMissing reported"
    );
    assert_eq!(api.live().await.patches.len(), 1);

    report_missing_runner(&api.client(), &written, &reported, &ag).await;
    assert!(
        reported.lock().await.contains(&id),
        "the accepted PATCH marks it reported"
    );
    assert_eq!(api.live().await.patches.len(), 2);

    report_missing_runner(&api.client(), &written, &reported, &ag).await;
    assert_eq!(
        api.live().await.patches.len(),
        2,
        "once reported, the loop does not re-patch"
    );

    // UID dimension preserved: a re-created same-name Agent reports again.
    api.replace(Some(Live::agent("ag-1", "uid-2", objs::PHASE_PENDING)))
        .await;
    report_missing_runner(&api.client(), &written, &reported, &view("uid-2")).await;
    assert_eq!(
        api.live().await.patches.len(),
        3,
        "a re-created object instance is reported again"
    );
    assert!(reported.lock().await.contains(&dedupe_id(&view("uid-2"))));
}

fn record(key: &str, uid: &str) -> AgentRecord {
    let raw = json!({
        "metadata": {"name": key.split('/').nth(1).unwrap_or(key),
                     "namespace": key.split('/').next().unwrap_or("default"),
                     "uid": uid, "resourceVersion": "1"},
        "spec": {"prompt": "do it"},
        "status": {"phase": "Pending"}
    });
    AgentRecord {
        view: objs::agent_view(&raw).unwrap(),
        raw,
    }
}

/// Entries of instances that vanished from the desired map (deleted,
/// re-created, unscheduled) are pruned from the dedupe cache and the
/// reported-set; live ones stay.
#[tokio::test]
async fn instance_caches_are_pruned_with_the_desired_map() {
    let written: Written = Arc::new(Mutex::new(BTreeMap::new()));
    let reported = Arc::new(Mutex::new(BTreeSet::new()));
    for id in [
        "default/ag-1#uid-1",
        "default/ag-1#uid-2",
        "default/ag-2#uid-9",
    ] {
        written
            .lock()
            .await
            .insert(id.to_string(), pending_body("X"));
        reported.lock().await.insert(id.to_string());
    }
    let snapshot = vec![record("default/ag-1", "uid-2")];
    prune_instance_caches(&written, &reported, &snapshot).await;
    let ids: Vec<String> = written.lock().await.keys().cloned().collect();
    assert_eq!(ids, vec!["default/ag-1#uid-2".to_string()]);
    assert_eq!(reported.lock().await.len(), 1);
    assert!(reported.lock().await.contains("default/ag-1#uid-2"));
}
