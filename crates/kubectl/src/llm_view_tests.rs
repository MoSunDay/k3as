//! Unit and wire-level tests for `kubectl` `Llm` support (`get`/`apply`/
//! `delete`/`describe llm`, short name `llm`, custom table columns) (TODO **03-2**).

use serde_json::json;

use crate::describe::{describe, render_describe};
use crate::http::HttpClient;
use crate::llm_view::render_llm_table;
use crate::verbs::{apply, delete, get, resolve_target, Output, INITPRO_API_VERSION};

const LLM_YAML: &str = "\
apiVersion: init-pro.io/v1
kind: Llm
metadata:
  name: qwen4
  namespace: ai
spec:
  engine: orlm
  gpu:
    count: 2
    computeArch: sm_70
  models:
    - alias: qwen4
      path: /opt/models/Qwen4-35B-A3B-FP8
      mtpDraft: 3
      precision: fp8
      default: true
  runtime:
    maxBatch: 4
    adaptiveMtp: true
  serve:
    port: 9001
    exposeViaRouter: true
    cacheSaltAffinity: true
";

fn sample_llm_json() -> serde_json::Value {
    json!({
        "apiVersion": "init-pro.io/v1",
        "kind": "Llm",
        "metadata": {"name": "qwen4", "namespace": "ai"},
        "spec": {
            "engine": "orlm",
            "gpu": {"count": 2, "computeArch": "sm_70", "minVramMiB": 32768},
            "models": [
                {"alias": "qwen4", "path": "/opt/models/Qwen4-35B-A3B-FP8", "gpuPartition": "0,1", "mtpDraft": 3, "precision": "fp8", "default": true}
            ],
            "runtime": {"maxBatch": 4, "adaptiveMtp": true, "cudaGraph": true},
            "serve": {"port": 9001, "exposeViaRouter": true, "routerHost": "llm.k3as.local", "cacheSaltAffinity": true}
        },
        "status": {
            "phase": "Ready",
            "nodeName": "node03",
            "allocatedGpus": [0, 1],
            "endpoint": "http://192.168.31.224:9001",
            "loadedModels": ["qwen4"],
            "residentModels": ["qwen4", "coder"],
            "conditions": [{"type": "Ready", "status": "True", "reason": "Serving", "message": "ok"}]
        }
    })
}

async fn serve_once(response: String) -> (u16, std::sync::Arc<std::sync::Mutex<Vec<u8>>>) {
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let captured = Arc::new(Mutex::new(Vec::new()));
    let sink = captured.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let Ok((mut sock, _)) = listener.accept().await else {
            return;
        };
        let mut buf = [0u8; 8192];
        while let Ok(n) = sock.read(&mut buf).await {
            if n == 0 {
                break;
            }
            sink.lock().unwrap().extend_from_slice(&buf[..n]);
            let seen = sink.lock().unwrap().clone();
            if let Some(p) = seen.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&seen[..p]).to_ascii_lowercase();
                let body_len: usize = head
                    .lines()
                    .find_map(|l| {
                        l.strip_prefix("content-length:")
                            .and_then(|v| v.trim().parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                if seen.len() >= p + 4 + body_len {
                    break;
                }
            }
        }
        let _ = sock.write_all(response.as_bytes()).await;
        let _ = sock.shutdown().await;
    });
    (port, captured)
}

fn http_response(status: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn client(port: u16) -> HttpClient {
    HttpClient::parse(&format!("http://127.0.0.1:{port}")).unwrap()
}

#[test]
fn resolve_target_accepts_llm_aliases() {
    for alias in ["llm", "llms", "LLM", "Llms"] {
        assert_eq!(
            resolve_target(alias).unwrap(),
            (INITPRO_API_VERSION, "llms")
        );
    }
}

#[test]
fn render_llm_table_has_expected_columns_and_values() {
    let pending = json!({
        "apiVersion": "init-pro.io/v1",
        "kind": "Llm",
        "metadata": {"name": "coder"},
        "spec": {
            "engine": "orlm",
            "gpu": {"count": 1},
            "models": [{"alias": "qwen-coder", "path": "/opt/models/coder"}]
        }
    });
    let table = render_llm_table(&[sample_llm_json(), pending]);
    let lines: Vec<&str> = table.lines().collect();
    assert_eq!(lines.len(), 3);
    for col in [
        "NAME", "ENGINE", "NODE", "GPUS", "MODELS", "PHASE", "ENDPOINT",
    ] {
        assert!(lines[0].contains(col), "header missing {col}: {}", lines[0]);
    }
    assert!(lines[1].contains("qwen4"));
    assert!(lines[1].contains("orlm"));
    assert!(lines[1].contains("node03"));
    assert!(lines[1].contains("2(0,1)"));
    assert!(lines[1].contains("Ready"));
    assert!(lines[1].contains("http://192.168.31.224:9001"));

    assert!(lines[2].contains("coder"));
    assert!(lines[2].contains("<none>"));
    assert!(lines[2].contains("qwen-coder"));
    assert!(lines[2].contains("Pending"));
}

#[test]
fn render_describe_llm_contains_all_sections() {
    let text = render_describe(&sample_llm_json());
    for needle in [
        "Name:         qwen4",
        "Namespace:    ai",
        "Kind:         Llm",
        "Engine:       orlm",
        "Phase:        Ready",
        "Node:         node03",
        "Endpoint:     http://192.168.31.224:9001",
        "Compute Arch:   sm_70",
        "Allocated:      [0, 1]",
        "qwen4 (default): /opt/models/Qwen4-35B-A3B-FP8",
        "Max Batch:      4",
        "host=llm.k3as.local",
        "cacheSaltAffinity=true",
        "Loaded Models: qwen4",
        "Resident Models: qwen4, coder",
        "Ready: True (Serving)",
    ] {
        assert!(
            text.contains(needle),
            "describe missing {needle:?}:\n{text}"
        );
    }
}

#[tokio::test]
async fn wire_apply_get_describe_delete_llm() {
    // 1. apply
    let path = std::env::temp_dir().join(format!("init-pro-llm-apply-{}.yaml", std::process::id()));
    std::fs::write(&path, LLM_YAML).unwrap();
    let (port, cap) =
        serve_once(http_response("201 Created", &sample_llm_json().to_string())).await;
    let out = apply(&client(port), "default", path.to_str().unwrap())
        .await
        .unwrap();
    let _ = std::fs::remove_file(&path);
    assert_eq!(out, "Llm/qwen4 applied");
    let req_str = String::from_utf8_lossy(&cap.lock().unwrap()).to_string();
    assert!(
        req_str.starts_with(
            "PATCH /apis/init-pro.io/v1/namespaces/ai/llms/qwen4?fieldManager=init-pro-kubectl"
        ),
        "unexpected apply request: {req_str}"
    );

    // 2. get list table
    let list =
        json!({"apiVersion": "init-pro.io/v1", "kind": "LlmList", "items": [sample_llm_json()]});
    let (port, cap) = serve_once(http_response("200 OK", &list.to_string())).await;
    let table = get(
        &client(port),
        "ai",
        INITPRO_API_VERSION,
        "llms",
        None,
        Output::Table,
    )
    .await
    .unwrap();
    assert!(table.contains("ENDPOINT") && table.contains("2(0,1)"));
    let req_str = String::from_utf8_lossy(&cap.lock().unwrap()).to_string();
    assert!(req_str.starts_with("GET /apis/init-pro.io/v1/namespaces/ai/llms "));

    // 3. describe
    let (port, cap) = serve_once(http_response("200 OK", &sample_llm_json().to_string())).await;
    let desc = describe(&client(port), "ai", INITPRO_API_VERSION, "llms", "qwen4")
        .await
        .unwrap();
    assert!(desc.contains("Kind:         Llm") && desc.contains("Allocated:      [0, 1]"));
    let req_str = String::from_utf8_lossy(&cap.lock().unwrap()).to_string();
    assert!(req_str.starts_with("GET /apis/init-pro.io/v1/namespaces/ai/llms/qwen4 "));

    // 4. delete
    let (port, cap) = serve_once(http_response(
        "200 OK",
        &json!({"status": "Success"}).to_string(),
    ))
    .await;
    let del = delete(&client(port), "ai", INITPRO_API_VERSION, "llms", "qwen4")
        .await
        .unwrap();
    assert_eq!(del, "llms/qwen4 deleted");
    let req_str = String::from_utf8_lossy(&cap.lock().unwrap()).to_string();
    assert!(req_str.starts_with("DELETE /apis/init-pro.io/v1/namespaces/ai/llms/qwen4 "));
}
