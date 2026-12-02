//! Tests for the bounded terminal-Build history (TODO **T8.3**, Q56):
//! the pure planner (newest-N, active protection, deterministic ordering,
//! the R1 current-tag protection) and the reconcile-level behaviour over
//! the real `EmbeddedStorage` (owner isolation, idempotency, retryable
//! delete failures, per-pass cap, the tag flip-back regressions).
//!
//! Shared helpers live here; the planner cases are in [`plan_tests`], the
//! storage-backed sweep cases in [`reconcile_tests`] and the R1 flip-back
//! reconcile cases in [`flip_tests`], the stale-snapshot deletion gate in
//! [`stale_tests`] + [`stale_basis_tests`] and the LIST-vs-reclaim interleave
//! in [`interleave_tests`].

mod flip_tests;
mod interleave_tests;
mod plan_tests;
mod reconcile_tests;
mod stale_basis_tests;
mod stale_tests;
mod unknown_phase_tests;

use std::sync::Arc;

use serde_json::{json, Value};
use storage::{EmbeddedStorage, Key, KeyPrefix};

use crate::client::{Client, StorageClient};
use crate::controllers::pipeline::PipelineConfig;

// ===================== pure-planner helpers =====================

fn build(name: &str, phase: &str) -> Value {
    json!({
        "apiVersion": "init-pro.io/v1",
        "kind": "Build",
        "metadata": {"name": name, "namespace": "default"},
        "spec": {"image": {"repository": "team/web", "tag": "v1"}},
        "status": {"phase": phase},
    })
}

fn names(plan: &[Key]) -> Vec<&str> {
    plan.iter().map(|k| k.name.as_str()).collect()
}

fn refs(values: &[Value]) -> Vec<&Value> {
    values.iter().collect()
}

// ===================== storage-backed helpers =====================

fn client() -> Arc<dyn Client> {
    Arc::new(StorageClient::new(Arc::new(EmbeddedStorage::new())))
}

fn cfg() -> Option<PipelineConfig> {
    Some(PipelineConfig {
        registry_addr: "reg.local:5000".to_string(),
        scratch_dir: std::env::temp_dir().join("init-pro-pipeline-retention-tests"),
        docker_bin: "false".to_string(),
        default_timeout_seconds: 5,
        max_image_bytes: registry::DEFAULT_MAX_IMAGE_BYTES,
    })
}

/// A controller-owned (or not) child of pipeline `pipeline` / `uid`.
fn owned_build(name: &str, phase: &str, pipeline: &str, uid: &str, controller: bool) -> Value {
    let mut b = build(name, phase);
    if !pipeline.is_empty() {
        b["metadata"]["ownerReferences"] = json!([{
            "apiVersion": "init-pro.io/v1",
            "kind": "ServicePipeline",
            "name": pipeline,
            "uid": uid,
            "controller": controller,
        }]);
    }
    b
}

async fn create(client: &Arc<dyn Client>, value: Value) {
    let key = Key::new(
        "init-pro.io",
        "builds",
        "default",
        value["metadata"]["name"].as_str().unwrap(),
    );
    client.create(&key, value).await.unwrap();
}

async fn build_names(client: &Arc<dyn Client>) -> Vec<String> {
    let mut names: Vec<String> = client
        .list(&KeyPrefix::new(
            "init-pro.io",
            "builds",
            Some("default".to_string()),
        ))
        .await
        .unwrap()
        .iter()
        .map(|b| b["metadata"]["name"].as_str().unwrap().to_string())
        .collect();
    names.sort();
    names
}
