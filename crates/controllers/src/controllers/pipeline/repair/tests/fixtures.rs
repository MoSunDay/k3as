//! Shared fixtures for the commit-point tests (TODO **T8.3**/**T8.5**,
//! decisions **Q56**/**Q58**): the stable Deployment/Service pair, the
//! entry `TrafficSplit`, the pipeline shapes, one reconcile pass and the
//! readers the assertions use. The interleaving client is
//! [`crate::controllers::pipeline::test_support`].

use std::sync::Arc;

use serde_json::{json, Value};
use storage::{EmbeddedStorage, Key, KeyPrefix};

use crate::client::StorageClient;
use crate::controllers::pipeline::{reconcile, PipelineConfig};
use crate::object::resource_version;

use crate::controllers::pipeline::test_support::{interleave, Call, Hook, TestClient, Trigger};

pub(super) fn client() -> TestClient {
    Arc::new(StorageClient::new(Arc::new(EmbeddedStorage::new())))
}

pub(super) fn cfg() -> Option<PipelineConfig> {
    Some(PipelineConfig {
        registry_addr: "reg.local:5000".to_string(),
        scratch_dir: std::env::temp_dir().join("init-pro-pipeline-repair-tests"),
        docker_bin: "false".to_string(),
        default_timeout_seconds: 5,
        max_image_bytes: registry::DEFAULT_MAX_IMAGE_BYTES,
    })
}

// ===================== keys =====================

pub(super) fn sp_key() -> Key {
    Key::new("init-pro.io", "servicepipelines", "default", "web")
}

pub(super) fn dep_key() -> Key {
    Key::new("apps", "deployments", "default", "web")
}

pub(super) fn svc_key() -> Key {
    Key::new("", "services", "default", "web-stable")
}

pub(super) fn split_key() -> Key {
    Key::new("init-pro.io", "trafficsplits", "default", "web")
}

pub(super) fn canary_dep_key() -> Key {
    Key::new("apps", "deployments", "default", "web-canary")
}

pub(super) fn canary_svc_key() -> Key {
    Key::new("", "services", "default", "web-stable-canary")
}

pub(super) fn build_key(name: &str) -> Key {
    Key::new("init-pro.io", "builds", "default", name)
}

// ===================== objects =====================

/// The stable pair runs `image`; the entry split is wired to the stable
/// Service at 100.
pub(super) async fn seed_stable_pair(client: &TestClient, image: &str) {
    client
        .create(
            &dep_key(),
            json!({
                "apiVersion": "apps/v1",
                "kind": "Deployment",
                "metadata": {"name": "web", "namespace": "default"},
                "spec": {
                    "replicas": 2,
                    "selector": {"matchLabels": {"app": "web"}},
                    "template": {
                        "metadata": {"labels": {"app": "web"}},
                        "spec": {"containers": [{"name": "app", "image": image}]},
                    },
                },
            }),
        )
        .await
        .unwrap();
    client
        .create(
            &svc_key(),
            json!({
                "apiVersion": "v1",
                "kind": "Service",
                "metadata": {"name": "web-stable", "namespace": "default"},
                "spec": {
                    "type": "NodePort",
                    "selector": {"app": "web"},
                    "ports": [{"name": "http", "port": 80, "targetPort": 8080, "nodePort": 30080}],
                },
            }),
        )
        .await
        .unwrap();
    client
        .create(
            &split_key(),
            json!({
                "apiVersion": "init-pro.io/v1",
                "kind": "TrafficSplit",
                "metadata": {"name": "web", "namespace": "default"},
                "spec": {"service": "web-entry", "backends": [{"service": "web-stable", "weight": 100}]},
            }),
        )
        .await
        .unwrap();
}

/// A `ServicePipeline` on `tag`. `release` adds the canary config (one 50%
/// step with a long soak); `observed` seeds an earlier promotion
/// (`status {phase: Promoted, observedTag}`).
pub(super) async fn create_pipeline(
    client: &TestClient,
    tag: &str,
    release: bool,
    observed: Option<&str>,
) -> Value {
    let mut spec = json!({
        "image": {"repository": "team/web", "tag": tag},
        "source": {"context": "/src/web"},
        "target": {"deployment": "web", "container": "app"},
    });
    if release {
        spec["release"] = json!({
            "trafficSplit": "web",
            "stableService": "web-stable",
            "steps": [{"weight": 50, "pauseSeconds": 600}],
        });
    }
    let mut sp = json!({
        "apiVersion": "init-pro.io/v1",
        "kind": "ServicePipeline",
        "metadata": {"name": "web", "namespace": "default"},
        "spec": spec,
    });
    if let Some(tag) = observed {
        sp["status"] = json!({"phase": "Promoted", "observedTag": tag});
    }
    client.create(&sp_key(), sp).await.unwrap()
}

/// A `Build` child of `web` for `tag` in `phase` -- what the Build worker
/// leaves behind.
pub(super) async fn create_build(
    client: &TestClient,
    sp: &Value,
    name: &str,
    tag: &str,
    phase: &str,
) -> Value {
    client
        .create(
            &build_key(name),
            json!({
                "apiVersion": "init-pro.io/v1",
                "kind": "Build",
                "metadata": {
                    "name": name,
                    "namespace": "default",
                    "ownerReferences": [{
                        "apiVersion": "init-pro.io/v1",
                        "kind": "ServicePipeline",
                        "name": "web",
                        "uid": sp["metadata"]["uid"],
                        "controller": true,
                    }],
                },
                "spec": {"image": {"repository": "team/web", "tag": tag}},
                "status": {"phase": phase, "image": format!("team/web:{tag}")},
            }),
        )
        .await
        .unwrap()
}

// ===================== committed-but-unapplied promotions =====================

/// The stable Deployment's first-container image (`None` when absent).
pub(super) async fn stable_image(client: &TestClient) -> Option<String> {
    image(&stored(client, &dep_key()).await).map(str::to_string)
}

/// Plain promote of `v2` from a pipeline converged on `v1`: the commit
/// (`Promoted v2` + promotion marker) lands and the worker dies on the
/// image patch's read. The stable Deployment still runs `v1`.
pub(super) async fn committed_plain_v2(client: &TestClient) -> Value {
    seed_stable_pair(client, "team/web:v1").await;
    let sp = create_pipeline(client, "v1", false, Some("v1")).await;
    create_build(client, &sp, "web-v1-r00", "v1", "Succeeded").await;
    let sp = set_tag(client, &sp, "v2").await;
    create_build(client, &sp, "web-v2-r00", "v2", "Succeeded").await;
    let dying = interleave(
        client.clone(),
        Some(Trigger {
            call: Call::Get,
            key: dep_key(),
            hit: 1,
            hook: Hook::Crash,
        }),
    );
    let dying_client: TestClient = dying.clone();
    reconcile(&dying_client, &sp, &cfg())
        .await
        .expect_err("the crash surfaces to the caller");
    let committed = stored_sp(client).await;
    assert_eq!(phase(&committed), "Promoted", "the commit landed first");
    assert_eq!(committed["status"]["observedTag"], json!("v2"));
    assert_eq!(committed["status"]["pending"]["kind"], json!("promotion"));
    assert_eq!(
        stable_image(client).await.as_deref(),
        Some("team/web:v1"),
        "the effect never ran"
    );
    committed
}

/// Canary promote of `v2`: the soak of the single 50% step has elapsed,
/// the promote commit (`Promoted v2` + canary promotion marker) lands and
/// the worker dies on the image patch's read. The stable Deployment still
/// runs `v1`; both children exist and the split still weights the canary.
pub(super) async fn committed_canary_v2(client: &TestClient) -> Value {
    let mut rolling = roll_v2(client).await;
    rolling["status"]["rollout"]["since"] = json!("2020-01-01T00:00:00Z");
    let revision = resource_version(&rolling);
    let ready = client.update(&sp_key(), rolling, revision).await.unwrap();
    // `roll` reads the stable Deployment once to clone it (hit 1); the
    // crash lands on the image patch's read (hit 2), i.e. after the commit.
    let dying = interleave(
        client.clone(),
        Some(Trigger {
            call: Call::Get,
            key: dep_key(),
            hit: 2,
            hook: Hook::Crash,
        }),
    );
    let dying_client: TestClient = dying.clone();
    reconcile(&dying_client, &ready, &cfg())
        .await
        .expect_err("the crash surfaces to the caller");
    let committed = stored_sp(client).await;
    assert_eq!(phase(&committed), "Promoted", "the commit landed first");
    assert_eq!(committed["status"]["observedTag"], json!("v2"));
    assert_eq!(committed["status"]["pending"]["kind"], json!("promotion"));
    assert_eq!(committed["status"]["pending"]["canary"], json!(true));
    assert_eq!(stable_image(client).await.as_deref(), Some("team/web:v1"));
    assert!(!stored(client, &canary_dep_key()).await.is_null());
    assert!(!stored(client, &canary_svc_key()).await.is_null());
    assert_eq!(
        weight(&stored(client, &split_key()).await, "web-stable-canary"),
        50,
        "fixture: the split was never reset"
    );
    committed
}

// ===================== reads + passes =====================

pub(super) async fn stored(client: &TestClient, key: &Key) -> Value {
    client.get(key).await.unwrap().unwrap_or(Value::Null)
}

pub(super) async fn stored_sp(client: &TestClient) -> Value {
    stored(client, &sp_key()).await
}

pub(super) async fn builds(client: &TestClient) -> Vec<Value> {
    client
        .list(&KeyPrefix::new(
            "init-pro.io",
            "builds",
            Some("default".to_string()),
        ))
        .await
        .unwrap()
}

/// One real reconcile pass from `sp`; returns the stored pipeline.
pub(super) async fn pass(client: &TestClient, sp: &Value) -> Value {
    reconcile(client, sp, &cfg()).await.unwrap();
    stored_sp(client).await
}

/// Operator edit: set `spec.image.tag` (the status is left untouched).
pub(super) async fn set_tag(client: &TestClient, sp: &Value, tag: &str) -> Value {
    let mut next = sp.clone();
    next["spec"]["image"]["tag"] = json!(tag);
    client
        .update(&sp_key(), next, resource_version(sp))
        .await
        .unwrap()
}

/// Operator edit: `spec.release.abort: true`.
pub(super) async fn set_abort(client: &TestClient, sp: &Value) -> Value {
    let mut next = sp.clone();
    next["spec"]["release"]["abort"] = json!(true);
    client
        .update(&sp_key(), next, resource_version(sp))
        .await
        .unwrap()
}

/// Operator edit: clear `spec.release.abort`.
pub(super) async fn clear_abort(client: &TestClient, sp: &Value) -> Value {
    let mut next = sp.clone();
    if let Some(release) = next["spec"]["release"].as_object_mut() {
        release.remove("abort");
    }
    client
        .update(&sp_key(), next, resource_version(sp))
        .await
        .unwrap()
}

/// Roll the canary for `v2` (50%, long soak) from a pipeline promoted on
/// `v1`: returns the stored pipeline, `Rolling`, both children in place.
pub(super) async fn roll_v2(client: &TestClient) -> Value {
    seed_stable_pair(client, "team/web:v1").await;
    let sp = create_pipeline(client, "v1", true, Some("v1")).await;
    create_build(client, &sp, "web-v1-r00", "v1", "Succeeded").await;
    let sp = set_tag(client, &sp, "v2").await;
    create_build(client, &sp, "web-v2-r00", "v2", "Succeeded").await;
    let rolling = pass(client, &sp).await;
    assert_eq!(phase(&rolling), "Rolling", "fixture: the canary is rolling");
    rolling
}

// ===================== readers =====================

pub(super) fn name(object: &Value) -> &str {
    object
        .pointer("/metadata/name")
        .and_then(Value::as_str)
        .unwrap_or("")
}

pub(super) fn image(object: &Value) -> Option<&str> {
    object
        .pointer("/spec/template/spec/containers/0/image")
        .and_then(Value::as_str)
}

pub(super) fn weight(split: &Value, service: &str) -> i64 {
    split
        .pointer("/spec/backends")
        .and_then(Value::as_array)
        .and_then(|backends| {
            backends
                .iter()
                .find(|b| b.get("service").and_then(Value::as_str) == Some(service))
        })
        .and_then(|b| b.get("weight"))
        .and_then(Value::as_i64)
        .unwrap_or(0)
}

/// `status.phase` (empty when absent).
pub(super) fn phase(sp: &Value) -> String {
    text(sp, "/status/phase")
}

/// `status.conditions[0].reason` (empty when absent).
pub(super) fn reason(sp: &Value) -> String {
    text(sp, "/status/conditions/0/reason")
}

/// A string at `pointer` (empty when absent).
pub(super) fn text(sp: &Value, pointer: &str) -> String {
    sp.pointer(pointer)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}
