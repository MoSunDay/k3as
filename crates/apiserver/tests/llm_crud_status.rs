//! End-to-end `init-pro.io/v1 Llm` CRUD, Watch, admission, and `/status` CAS
//! integration tests (TODO **03-2**).

use std::sync::Arc;
use std::time::Duration;

use api::SchemaRegistry;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use storage::{EmbeddedStorage, StorageBackend};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tower::ServiceExt;

const COLLECTION: &str = "/apis/init-pro.io/v1/namespaces/default/llms";

fn served() -> SchemaRegistry {
    let mut reg = SchemaRegistry::with_core_v1();
    api::llm::register(&mut reg);
    reg
}

fn app(store: Arc<EmbeddedStorage>) -> axum::Router {
    let any: Arc<dyn StorageBackend> = store;
    apiserver::api_app(Arc::new(served()), any, "127.0.0.1:6443".into())
}

fn sample_llm(name: &str) -> Value {
    json!({
        "apiVersion": "init-pro.io/v1",
        "kind": "Llm",
        "metadata": {"name": name, "namespace": "default", "labels": {"tier": "gpu"}},
        "spec": {
            "engine": "orlm",
            "gpu": {"count": 2, "computeArch": "sm_70", "minVramMiB": 32768},
            "models": [
                {"alias": "qwen4", "path": "/opt/models/Qwen4-35B-A3B-FP8", "mtpDraft": 3, "precision": "fp8", "default": true}
            ],
            "runtime": {"maxBatch": 4, "adaptiveMtp": true, "cudaGraph": true},
            "serve": {"port": 9001, "exposeViaRouter": true, "cacheSaltAffinity": true}
        }
    })
}

async fn post_json(store: Arc<EmbeddedStorage>, uri: &str, body: Value) -> (StatusCode, Value) {
    req(store, "POST", uri, Some("application/json"), Some(body)).await
}

async fn req(
    store: Arc<EmbeddedStorage>,
    method: &str,
    uri: &str,
    ct: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut b = Request::builder().method(method).uri(uri);
    if let Some(c) = ct {
        b = b.header("content-type", c);
    }
    let payload = body.map(|v| v.to_string()).unwrap_or_default();
    let resp = app(store)
        .oneshot(b.body(Body::from(payload)).unwrap())
        .await
        .unwrap();
    let code = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (code, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

#[tokio::test]
async fn llm_crud_ssa_and_admission_validation() {
    let store = Arc::new(EmbeddedStorage::new());

    // 1. Create valid Llm -> 201
    let (code, created) = post_json(store.clone(), COLLECTION, sample_llm("qwen4")).await;
    assert_eq!(code, StatusCode::CREATED, "{created}");
    assert_eq!(created["metadata"]["name"], "qwen4");
    assert!(created["metadata"]["uid"].as_str().is_some());
    assert!(created["metadata"]["resourceVersion"].as_str().is_some());

    // 2. GET item & list -> 200
    let (code, got) = req(
        store.clone(),
        "GET",
        &format!("{COLLECTION}/qwen4"),
        None,
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(got["spec"]["gpu"]["count"], 2);
    let (code, list) = req(store.clone(), "GET", COLLECTION, None, None).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(list["items"].as_array().unwrap().len(), 1);

    // 3. Merge-PATCH spec.runtime.maxBatch -> 200
    let (code, patched) = req(
        store.clone(),
        "PATCH",
        &format!("{COLLECTION}/qwen4"),
        Some("application/merge-patch+json"),
        Some(json!({"spec": {"runtime": {"maxBatch": 6}}})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{patched}");
    assert_eq!(patched["spec"]["runtime"]["maxBatch"], 6);

    // 4. Admission rejects illegal fields on POST (422 Invalid)
    for (label, bad) in [
        (
            "maxBatch > 6",
            json!({"apiVersion":"init-pro.io/v1","kind":"Llm","metadata":{"name":"b1"},"spec":{"runtime":{"maxBatch":7},"models":[{"alias":"m","path":"/opt/m"}]}}),
        ),
        (
            "mtpDraft > 5",
            json!({"apiVersion":"init-pro.io/v1","kind":"Llm","metadata":{"name":"b2"},"spec":{"models":[{"alias":"m","path":"/opt/m","mtpDraft":6}]}}),
        ),
        (
            "gpu.count == 0",
            json!({"apiVersion":"init-pro.io/v1","kind":"Llm","metadata":{"name":"b3"},"spec":{"gpu":{"count":0},"models":[{"alias":"m","path":"/opt/m"}]}}),
        ),
        (
            "path traversal",
            json!({"apiVersion":"init-pro.io/v1","kind":"Llm","metadata":{"name":"b4"},"spec":{"models":[{"alias":"m","path":"/opt/../etc/passwd"}]}}),
        ),
        (
            "secret leak",
            json!({"apiVersion":"init-pro.io/v1","kind":"Llm","metadata":{"name":"b5"},"spec":{"models":[{"alias":"sk-secret123","path":"/opt/m"}]}}),
        ),
    ] {
        let (code, err) = post_json(store.clone(), COLLECTION, bad).await;
        assert_eq!(
            code,
            StatusCode::UNPROCESSABLE_ENTITY,
            "case {label}: {err}"
        );
    }

    // 5. DELETE -> 200, subsequent GET -> 404
    let (code, _) = req(
        store.clone(),
        "DELETE",
        &format!("{COLLECTION}/qwen4"),
        None,
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    let (code, _) = req(
        store.clone(),
        "GET",
        &format!("{COLLECTION}/qwen4"),
        None,
        None,
    )
    .await;
    assert_eq!(code, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn llm_status_subresource_preserves_spec_and_enforces_cas_409() {
    let store = Arc::new(EmbeddedStorage::new());
    let (code, created) = post_json(store.clone(), COLLECTION, sample_llm("qwen4")).await;
    assert_eq!(code, StatusCode::CREATED);
    let rv1 = created["metadata"]["resourceVersion"]
        .as_str()
        .unwrap()
        .to_string();
    let uid = created["metadata"]["uid"].as_str().unwrap().to_string();
    let status_uri = format!("{COLLECTION}/qwen4/status");

    // 1. PUT /status updates ONLY .status — attempted spec/label mutation is ignored.
    let (code, updated) = req(
        store.clone(),
        "PUT",
        &status_uri,
        Some("application/json"),
        Some(json!({
            "apiVersion": "init-pro.io/v1",
            "kind": "Llm",
            "metadata": {
                "name": "qwen4",
                "namespace": "default",
                "uid": uid,
                "resourceVersion": rv1,
                "labels": {"tier": "hijacked"}
            },
            "spec": {"gpu": {"count": 8}, "models": [{"alias": "evil", "path": "/tmp/evil"}]},
            "status": {
                "phase": "Ready",
                "nodeName": "node03",
                "allocatedGpus": [0, 1],
                "endpoint": "http://192.168.31.224:9001",
                "loadedModels": ["qwen4"]
            }
        })),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{updated}");
    assert_eq!(updated["status"]["phase"], "Ready");
    assert_eq!(updated["status"]["allocatedGpus"], json!([0, 1]));
    assert_eq!(
        updated["spec"]["gpu"]["count"], 2,
        "spec must not be overwritten"
    );
    assert_eq!(
        updated["metadata"]["labels"]["tier"], "gpu",
        "metadata must not be overwritten"
    );

    // 2. Stale resourceVersion on PUT /status -> 409 Conflict with zero writes.
    let (code, conflict) = req(
        store.clone(),
        "PUT",
        &status_uri,
        Some("application/json"),
        Some(json!({
            "apiVersion": "init-pro.io/v1",
            "kind": "Llm",
            "metadata": {"name": "qwen4", "resourceVersion": rv1},
            "status": {"phase": "Failed"}
        })),
    )
    .await;
    assert_eq!(code, StatusCode::CONFLICT, "{conflict}");

    // 3. Mismatched UID -> 409 Conflict.
    let (code, _) = req(
        store.clone(),
        "PUT",
        &status_uri,
        Some("application/json"),
        Some(json!({
            "apiVersion": "init-pro.io/v1",
            "kind": "Llm",
            "metadata": {"name": "qwen4", "uid": "00000000-0000-0000-0000-000000000000"},
            "status": {"phase": "Failed"}
        })),
    )
    .await;
    assert_eq!(code, StatusCode::CONFLICT);

    // 4. Body without .status -> 422 Invalid.
    let (code, _) = req(
        store.clone(),
        "PUT",
        &status_uri,
        Some("application/json"),
        Some(json!({"apiVersion": "init-pro.io/v1", "kind": "Llm", "metadata": {"name": "qwen4"}})),
    )
    .await;
    assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY);

    // 5. ?dryRun=All rejected (400) with zero writes.
    let (code, _) = req(
        store.clone(),
        "PUT",
        &format!("{status_uri}?dryRun=All"),
        Some("application/json"),
        Some(json!({"apiVersion": "init-pro.io/v1", "kind": "Llm", "metadata": {"name": "qwen4"}, "status": {"phase": "Failed"}})),
    )
    .await;
    assert_eq!(code, StatusCode::BAD_REQUEST);

    // 6. PATCH /status (merge-patch) updates .status while keeping spec untouched,
    //    and stale explicit RV on PATCH /status returns 409 Conflict.
    let (code, patched) = req(
        store.clone(),
        "PATCH",
        &status_uri,
        Some("application/merge-patch+json"),
        Some(json!({"spec": {"gpu": {"count": 9}}, "status": {"phase": "Swapping"}})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{patched}");
    assert_eq!(patched["status"]["phase"], "Swapping");
    assert_eq!(patched["spec"]["gpu"]["count"], 2);

    let (code, _) = req(
        store.clone(),
        "PATCH",
        &status_uri,
        Some("application/merge-patch+json"),
        Some(json!({"metadata": {"resourceVersion": rv1}, "status": {"phase": "Degraded"}})),
    )
    .await;
    assert_eq!(code, StatusCode::CONFLICT);

    // 7. Missing Llm -> 404 NotFound (status never creates).
    let (code, _) = req(
        store.clone(),
        "PUT",
        &format!("{COLLECTION}/ghost/status"),
        Some("application/json"),
        Some(json!({"apiVersion": "init-pro.io/v1", "kind": "Llm", "metadata": {"name": "ghost"}, "status": {"phase": "Ready"}})),
    )
    .await;
    assert_eq!(code, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn llm_watch_streams_added_status_modified_and_deleted() {
    let store = Arc::new(EmbeddedStorage::new());
    let router = app(store.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    tokio::time::sleep(Duration::from_millis(40)).await;

    let mut watch = TcpStream::connect(addr).await.unwrap();
    watch
        .write_all(
            format!("GET {COLLECTION}?watch=1 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").as_bytes(),
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;

    let (c1, _) = req(
        store.clone(),
        "POST",
        COLLECTION,
        Some("application/json"),
        Some(sample_llm("w1")),
    )
    .await;
    assert_eq!(c1, StatusCode::CREATED);
    let (c2, _) = req(
        store.clone(),
        "PUT",
        &format!("{COLLECTION}/w1/status"),
        Some("application/json"),
        Some(json!({
            "apiVersion": "init-pro.io/v1",
            "kind": "Llm",
            "metadata": {"name": "w1"},
            "status": {"phase": "Ready", "nodeName": "node03", "allocatedGpus": [2]}
        })),
    )
    .await;
    assert_eq!(c2, StatusCode::OK);
    let (c3, _) = req(
        store.clone(),
        "DELETE",
        &format!("{COLLECTION}/w1"),
        None,
        None,
    )
    .await;
    assert_eq!(c3, StatusCode::OK);

    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Ok(n)) =
            tokio::time::timeout(Duration::from_millis(150), watch.read(&mut chunk)).await
        {
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            let text = String::from_utf8_lossy(&buf);
            if text.contains("\"ADDED\"")
                && text.contains("\"MODIFIED\"")
                && text.contains("\"DELETED\"")
            {
                break;
            }
        }
    }
    let text = String::from_utf8_lossy(&buf);
    assert!(text.contains("\"ADDED\""), "missing ADDED in watch: {text}");
    assert!(
        text.contains("\"MODIFIED\"") && text.contains("\"Ready\""),
        "missing status MODIFIED in watch: {text}"
    );
    assert!(
        text.contains("\"DELETED\""),
        "missing DELETED in watch: {text}"
    );
}
