//! Status write-back fence regressions (T7.1 Phase B, Q37; review): the
//! REAL strategic merge behind a deterministic fake apiserver
//! ([`super::fake`]) proves the `Scheduled` condition survives a `Ready`
//! write, that a recreated same-name Agent (new uid) is never patched,
//! that a CAS conflict is re-read + replayed on the SAME uid only, that
//! a rejection never poisons the dedupe cache, and that the live-state
//! precondition of the orphan reset yields to a terminal phase.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::sync::Mutex;

use super::fake::{fake_agent_api, item_path, Inject, Live};
use super::*;
use crate::agent_objects as objs;

fn view(uid: &str, phase: &str) -> objs::AgentView {
    objs::AgentView {
        key: "default/ag-1".to_string(),
        uid: uid.to_string(),
        name: "ag-1".to_string(),
        namespace: "default".to_string(),
        node_name: Some("node-1".to_string()),
        phase: phase.to_string(),
        prompt: "do it".to_string(),
        model: None,
        agent: None,
    }
}

fn running_body() -> Value {
    objs::status_patch(
        objs::PHASE_RUNNING,
        &[objs::condition(
            objs::COND_READY,
            "True",
            "Executing",
            "runner started",
        )],
    )
}

fn scheduled_kept(v: &Value) -> bool {
    v.pointer("/status/conditions")
        .and_then(Value::as_array)
        .is_some_and(|cs| {
            cs.iter()
                .any(|c| c["type"] == "Scheduled" && c["status"] == "True")
        })
}

async fn fake(object: Option<Value>) -> super::fake::FakeAgentApi {
    fake_agent_api(Live {
        object: object.map(|mut v| {
            v["metadata"]["resourceVersion"] = json!("7");
            v
        }),
        rv: 7,
        ..Live::default()
    })
    .await
}

/// THE condition-preservation regression: the runner's `Ready` write is a
/// strategic merge (merge key `type`), so the scheduler's `Scheduled`
/// condition survives, the wire body carries the live RV as the CAS
/// precondition, and the dedupe cache holds the LOGICAL body (no RV).
#[tokio::test]
async fn ready_write_preserves_scheduled_and_is_rv_fenced() {
    let api = fake(Some(Live::agent("ag-1", "uid-1", objs::PHASE_PENDING))).await;
    let written: Written = Arc::new(Mutex::new(BTreeMap::new()));
    let body = running_body();

    assert_eq!(
        patch_if_changed(&api.client(), &written, &view("uid-1", "Pending"), &body).await,
        PatchOutcome::Applied
    );
    let live = api.live().await;
    assert_eq!(live.patches.len(), 1);
    assert_eq!(live.patches[0]["metadata"]["resourceVersion"], json!("7"));
    assert_eq!(live.patches[0]["status"]["phase"], json!("Running"));
    let obj = live.object.unwrap();
    assert_eq!(objs::phase_of(&obj), objs::PHASE_RUNNING);
    assert!(
        scheduled_kept(&obj),
        "strategic merge must keep the Scheduled condition: {obj}"
    );
    assert_eq!(obj["metadata"]["resourceVersion"], json!("8"));
    assert_eq!(
        written
            .lock()
            .await
            .get(&dedupe_id(&view("uid-1", "Pending"))),
        Some(&body),
        "the cache holds the logical body, never the changing RV"
    );

    // Same body again: deduped, nothing sent.
    assert_eq!(
        patch_if_changed(&api.client(), &written, &view("uid-1", "Pending"), &body).await,
        PatchOutcome::Deduped
    );
    assert_eq!(api.live().await.patches.len(), 1);
}

/// UID fence: a same-name object recreated under ANOTHER uid is re-read
/// (one GET), recognised, and never patched nor cached.
#[tokio::test]
async fn recreated_same_name_agent_is_never_patched() {
    let api = fake(Some(Live::agent("ag-1", "uid-2", objs::PHASE_PENDING))).await;
    let written: Written = Arc::new(Mutex::new(BTreeMap::new()));
    let ag = view("uid-1", "Pending");

    assert_eq!(
        patch_if_changed(&api.client(), &written, &ag, &running_body()).await,
        PatchOutcome::Gone
    );
    let live = api.live().await;
    assert_eq!(live.gets, 1, "the fence re-reads the live object");
    assert!(
        live.patches.is_empty(),
        "a different uid must never be patched"
    );
    assert!(written.lock().await.is_empty(), "nothing was confirmed");
    // The recreated instance is untouched.
    let obj = live.object.unwrap();
    assert_eq!(objs::object_uid(&obj), Some("uid-2"));
    assert_eq!(objs::phase_of(&obj), objs::PHASE_PENDING);
}

/// CAS conflict -> bounded re-GET + replay on the SAME uid with the FRESH
/// RV: the losing PATCH carried RV 7, the replay carries RV 8.
#[tokio::test]
async fn cas_conflict_regets_and_replays_with_the_fresh_rv() {
    let api = fake(Some(Live::agent("ag-1", "uid-1", objs::PHASE_PENDING))).await;
    api.inject(Inject::WriteBefore(json!({"status": {"observed": 1}})))
        .await;
    let written: Written = Arc::new(Mutex::new(BTreeMap::new()));
    let body = running_body();

    assert_eq!(
        patch_if_changed(&api.client(), &written, &view("uid-1", "Pending"), &body).await,
        PatchOutcome::Applied
    );
    let live = api.live().await;
    let rvs: Vec<&str> = live
        .patches
        .iter()
        .filter_map(|p| {
            p.pointer("/metadata/resourceVersion")
                .and_then(Value::as_str)
        })
        .collect();
    assert_eq!(rvs, vec!["7", "8"], "stale, then the re-read RV");
    assert_eq!(live.gets, 2, "one re-read per round");
    let obj = live.object.unwrap();
    assert_eq!(objs::phase_of(&obj), objs::PHASE_RUNNING);
    assert_eq!(
        obj["status"]["observed"],
        json!(1),
        "the concurrent write survives"
    );
    assert!(scheduled_kept(&obj));
}

/// The conflict that reveals a re-create: the first PATCH loses the CAS,
/// the re-read sees ANOTHER uid -> the replay is abandoned (`Gone`), the
/// new instance keeps its Pending status.
#[tokio::test]
async fn conflict_that_reveals_another_uid_aborts_the_replay() {
    let api = fake(Some(Live::agent("ag-1", "uid-1", objs::PHASE_PENDING))).await;
    api.inject(Inject::ReplaceBefore(Live::agent(
        "ag-1",
        "uid-2",
        objs::PHASE_PENDING,
    )))
    .await;
    let written: Written = Arc::new(Mutex::new(BTreeMap::new()));

    assert_eq!(
        patch_if_changed(
            &api.client(),
            &written,
            &view("uid-1", "Pending"),
            &running_body()
        )
        .await,
        PatchOutcome::Gone
    );
    let live = api.live().await;
    assert_eq!(live.patches.len(), 1, "exactly the losing PATCH was sent");
    assert_eq!(live.gets, 2, "the re-read that spotted the new uid");
    let obj = live.object.unwrap();
    assert_eq!(objs::object_uid(&obj), Some("uid-2"));
    assert_eq!(objs::phase_of(&obj), objs::PHASE_PENDING, "never patched");
    assert!(written.lock().await.is_empty());
}

/// Deleted (404 on the re-read): `Gone`, zero PATCHes, nothing cached.
#[tokio::test]
async fn deleted_agent_is_gone_without_a_patch() {
    let api = fake(None).await;
    let written: Written = Arc::new(Mutex::new(BTreeMap::new()));

    assert_eq!(
        patch_if_changed(
            &api.client(),
            &written,
            &view("uid-1", "Pending"),
            &running_body()
        )
        .await,
        PatchOutcome::Gone
    );
    let live = api.live().await;
    assert_eq!(live.gets, 1);
    assert!(live.patches.is_empty());
    assert!(written.lock().await.is_empty());
}

/// Rejection / transport failure: `Failed` (not `Gone`), the body is NOT
/// confirmed, and the very same body is really re-sent on the next call.
#[tokio::test]
async fn rejected_or_dropped_patch_stays_retryable() {
    let api = fake(Some(Live::agent("ag-1", "uid-1", objs::PHASE_PENDING))).await;
    api.inject(Inject::Reject(503)).await;
    api.inject(Inject::Close).await;
    let written: Written = Arc::new(Mutex::new(BTreeMap::new()));
    let ag = view("uid-1", "Pending");
    let body = running_body();

    assert_eq!(
        patch_if_changed(&api.client(), &written, &ag, &body).await,
        PatchOutcome::Failed
    );
    assert!(!patch_if_changed(&api.client(), &written, &ag, &body)
        .await
        .is_confirmed());
    let live = api.live().await;
    assert_eq!(live.patches.len(), 2, "503 answer + one dropped connection");
    assert!(written.lock().await.is_empty(), "failures never confirm");

    assert_eq!(
        patch_if_changed(&api.client(), &written, &ag, &body).await,
        PatchOutcome::Applied,
        "the third call really sends the body again"
    );
    assert_eq!(api.live().await.patches.len(), 3);
}

/// Bounded replay: a server that keeps conflicting settles on `Failed`
/// after MAX_CAS_ROUNDS PATCHes (the next scan retries with a fresh record).
#[tokio::test]
async fn persistent_conflicts_are_bounded() {
    let api = fake(Some(Live::agent("ag-1", "uid-1", objs::PHASE_PENDING))).await;
    for _ in 0..MAX_CAS_ROUNDS {
        api.inject(Inject::WriteBefore(json!({}))).await;
    }
    let written: Written = Arc::new(Mutex::new(BTreeMap::new()));

    assert_eq!(
        patch_if_changed(
            &api.client(),
            &written,
            &view("uid-1", "Pending"),
            &running_body()
        )
        .await,
        PatchOutcome::Failed
    );
    let live = api.live().await;
    assert_eq!(live.patches.len(), MAX_CAS_ROUNDS);
    assert_eq!(live.gets, MAX_CAS_ROUNDS);
    assert!(written.lock().await.is_empty());
}

/// The live-state precondition of the orphan reset: the re-read shows a
/// TERMINAL phase (the racing terminal write landed) -> no PATCH at all.
#[tokio::test]
async fn live_precondition_yields_to_a_terminal_phase() {
    let api = fake(Some(Live::agent("ag-1", "uid-1", objs::PHASE_SUCCEEDED))).await;
    let written: Written = Arc::new(Mutex::new(BTreeMap::new()));
    let body = objs::status_patch(objs::PHASE_PENDING, &[fail_cond("Restarted", "x")]);

    assert_eq!(
        patch_if_changed_when(
            &api.client(),
            &written,
            &view("uid-1", "Running"),
            &body,
            |live| { objs::phase_of(live) == objs::PHASE_RUNNING }
        )
        .await,
        PatchOutcome::Gone
    );
    let live = api.live().await;
    assert!(live.patches.is_empty());
    assert_eq!(
        objs::phase_of(live.object.as_ref().unwrap()),
        objs::PHASE_SUCCEEDED
    );
    assert!(item_path("ag-1").ends_with("/agents/ag-1"));
}
