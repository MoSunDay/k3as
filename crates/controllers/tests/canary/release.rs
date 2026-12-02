//! Shared helpers of the dynamic canary tests (T8.5/Q58; review-closeout
//! r1/r2): operator edits of the live `spec`, release plans, status /
//! split readers, owned-canary identity listing and the storage-watch
//! status trail. Pure functions over the harness of `tests/canary.rs`.

use super::*;

pub(super) async fn patch_spec<F>(env: &Env, edit: F)
where
    F: Fn(&mut Value),
{
    let key = sp_key();
    loop {
        let sp = stored(&env.client, &key).await;
        assert!(sp.is_object(), "pipeline gone: {sp:?}");
        let mut next = sp.clone();
        edit(&mut next["spec"]);
        let rv = controllers::object::resource_version(&sp);
        match env.client.update(&key, next, rv).await {
            Ok(_) => return,
            Err(e) if e.is_conflict() => tokio::time::sleep(Duration::from_millis(10)).await,
            Err(e) => panic!("spec update failed: {e}"),
        }
    }
}

/// A release that parks mid-step: 50/50 soaked for a long time, so the
/// test can flip the spec inside the soak window.
pub(super) fn parked_release() -> Value {
    json!({
        "trafficSplit": "web", "stableService": "web-stable",
        "steps": [{"weight": 50, "pauseSeconds": 600}, {"weight": 100, "pauseSeconds": 0}],
    })
}

/// A release that promotes on the pass after its Build lands.
pub(super) fn fast_release() -> Value {
    json!({
        "trafficSplit": "web", "stableService": "web-stable",
        "steps": [{"weight": 100, "pauseSeconds": 0}],
    })
}

pub(super) fn sp_key() -> Key {
    key("init-pro.io", "servicepipelines", "web")
}

pub(super) fn split_key() -> Key {
    key("init-pro.io", "trafficsplits", "web")
}

pub(super) async fn stored_sp(env: &Env) -> Value {
    stored(&env.client, &sp_key()).await
}

pub(super) async fn stored_split(env: &Env) -> Value {
    stored(&env.client, &split_key()).await
}

pub(super) fn phase_of(sp: &Value) -> &str {
    sp.pointer("/status/phase")
        .and_then(Value::as_str)
        .unwrap_or("")
}

pub(super) fn ready_reason(sp: &Value) -> &str {
    sp.pointer("/status/conditions/0/reason")
        .and_then(Value::as_str)
        .unwrap_or("")
}

/// The reference the in-flight release rolls (`status.rollout.revision`).
pub(super) async fn rolling_reference(env: &Env) -> Option<String> {
    stored_sp(env)
        .await
        .pointer("/status/rollout/revision")
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// The split is back on `stable 100 / canary 0` (the canary backend may be
/// absent or retained at weight 0, Q58 D6).
pub(super) async fn split_at_rest(env: &Env) -> bool {
    let ts = stored_split(env).await;
    weight(&ts, "web-stable") == Some(100)
        && matches!(weight(&ts, "web-stable-canary"), None | Some(0))
}

/// The split publishes exactly `stable` / `canary` percent.
pub(super) async fn split_publishes(env: &Env, stable: i64, canary: i64) -> bool {
    let ts = stored_split(env).await;
    weight(&ts, "web-stable") == Some(stable) && weight(&ts, "web-stable-canary") == Some(canary)
}

/// Objects of `resource` whose labels at `path` carry this pipeline's canary
/// identity (`init-pro.io/pipeline=web` + `init-pro.io/canary=true`).
pub(super) async fn owned_canaries(
    env: &Env,
    group: &str,
    resource: &str,
    path: &str,
) -> Vec<Value> {
    let owned = |object: &Value| {
        let label = |k: &str| {
            object
                .pointer(&format!("{path}/{k}"))
                .and_then(Value::as_str)
        };
        label("init-pro.io~1pipeline") == Some("web")
            && label("init-pro.io~1canary") == Some("true")
    };
    env.client
        .list(&KeyPrefix::new(
            group,
            resource,
            Some("default".to_string()),
        ))
        .await
        .unwrap()
        .into_iter()
        .filter(owned)
        .collect()
}

/// Tags of the stored Build children, sorted (one child per tag expected).
pub(super) async fn build_tags(env: &Env) -> Vec<String> {
    let mut tags: Vec<String> = builds(&env.client)
        .await
        .iter()
        .filter_map(|b| b.pointer("/spec/image/tag").and_then(Value::as_str))
        .map(str::to_string)
        .collect();
    tags.sort();
    tags
}

/// Every `(phase, Ready reason)` the pipeline status is CAS-committed with,
/// read off the storage WATCH. The one-pass `RolledBack` verdict of a tag
/// transition is overwritten by the very next pass, so no poll can prove
/// it was ever the committed status; the watch delivers every revision.
/// Revisions without a `status.phase` (the status-less seed object) commit
/// no phase and are skipped.
#[derive(Clone)]
pub(super) struct StatusTrail(pub(super) Arc<Mutex<Vec<(String, String)>>>);

pub(super) fn spawn_status_recorder(client: &StorageClient) -> StatusTrail {
    let trail = StatusTrail(Arc::new(Mutex::new(Vec::new())));
    let sink = trail.clone();
    let client = client.clone();
    let prefix = KeyPrefix::new(
        "init-pro.io",
        "servicepipelines",
        Some("default".to_string()),
    );
    tokio::spawn(async move {
        loop {
            let Ok(mut watch) = client.watch(&prefix, None).await else {
                break;
            };
            loop {
                match watch.recv().await {
                    Some(storage::WatchEvent::Put(entry)) => {
                        let status = &entry.value["status"];
                        let field = |k: &str| {
                            status
                                .pointer(k)
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string()
                        };
                        let phase = field("/phase");
                        if phase.is_empty() {
                            continue; // status-less seed: nothing committed
                        }
                        sink.0
                            .lock()
                            .unwrap()
                            .push((phase, field("/conditions/0/reason")));
                    }
                    Some(_) => {}
                    None => break, // lagged / closed: re-watch live
                }
            }
        }
    });
    trail
}

/// Distinct resource versions of `key` seen while polling every 100 ms for
/// `ms` (how many real writes a settled object takes across resyncs).
pub(super) async fn sample_rvs(client: &StorageClient, key: &Key, ms: u64) -> Vec<u64> {
    let deadline = Instant::now() + Duration::from_millis(ms);
    let mut rvs = Vec::new();
    while Instant::now() < deadline {
        let rv = client
            .get(key)
            .await
            .unwrap()
            .and_then(|o| controllers::object::resource_version(&o));
        if rv.is_some_and(|rv| rvs.last() != Some(&rv)) {
            rvs.push(rv.unwrap_or_default());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    rvs
}

/// `status` with the per-write condition timestamps removed, for comparing
/// the CONTENT of two status writes (what the object says, not when).
pub(super) fn status_without_stamps(sp: &Value) -> Value {
    let mut status = sp["status"].clone();
    if let Some(conditions) = status
        .get_mut("conditions")
        .and_then(Value::as_array_mut)
        .and_then(|c| c.first_mut())
        .and_then(Value::as_object_mut)
    {
        conditions.remove("lastUpdateTime");
        conditions.remove("lastTransitionTime");
    }
    status
}

impl StatusTrail {
    /// The trail went through `phase` carrying `reason` at least once.
    pub(super) fn saw(&self, phase: &str, reason: &str) -> bool {
        self.0
            .lock()
            .unwrap()
            .iter()
            .any(|(p, r)| p == phase && r == reason)
    }

    /// Every committed phase is one of `allowed` (no detour through a
    /// failure or an unexpected terminal phase).
    pub(super) fn only(&self, allowed: &[&str]) -> bool {
        self.0
            .lock()
            .unwrap()
            .iter()
            .all(|(p, _)| allowed.contains(&p.as_str()))
    }
}
