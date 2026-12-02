//! D8 cases for the per-attempt provider broker (T7.7, Q63): the
//! `/`-separated operation grammar, per-attempt narrowing to the effective
//! `providerOperations`, path-joined upstream requests, de-chunked and
//! size-capped upstream replies, and upstream failure mapping.

use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;

fn cfg(url: &str, ops: &[&str]) -> BrokerConfig {
    BrokerConfig {
        upstream_url: url.to_string(),
        credential_header: "Authorization".to_string(),
        credential_value: "Bearer canary-SECRET".to_string(),
        allowed_operations: ops.iter().map(|s| s.to_string()).collect(),
    }
}

fn tmp(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!("init-pro-broker-d8-{tag}-{}", std::process::id()))
}

/// Fake OpenAI-compatible upstream: one canned raw HTTP response per
/// connection (in order), recording every request head it received.
async fn spawn_provider(responses: Vec<String>) -> (u16, Arc<Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let rec = recorded.clone();
    let responses = Arc::new(Mutex::new(responses));
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            let (rec, responses) = (rec.clone(), responses.clone());
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let _ = s.read_to_end(&mut buf).await; // broker uses Connection: close
                let head = String::from_utf8_lossy(&buf);
                let head = head.split("\r\n\r\n").next().unwrap_or("").to_string();
                rec.lock().unwrap().push(head);
                let canned = responses
                    .lock()
                    .unwrap()
                    .drain(..1)
                    .next()
                    .unwrap_or_else(|| {
                        "HTTP/1.1 500 OTF\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
                    });
                let _ = s.write_all(canned.as_bytes()).await;
                let _ = s.shutdown().await;
            });
        }
    });
    (port, recorded)
}

fn ok_json(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    )
}

/// Chunked encoding of `body` in `n` roughly equal chunks (+ trailers).
fn chunked(body: &str, chunks: usize) -> String {
    let size = body.len().div_ceil(chunks.max(1));
    let mut out = String::from(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
    );
    for part in body.as_bytes().chunks(size) {
        out.push_str(&format!("{:x}\r\n", part.len()));
        out.push_str(std::str::from_utf8(part).unwrap());
        out.push_str("\r\n");
    }
    out.push_str("0\r\n\r\n");
    out
}

async fn ask(socket: &Path, op: &str) -> Value {
    let mut s = tokio::net::UnixStream::connect(socket).await.unwrap();
    let msg = json!({ "op": op, "payload": { "model": "fake" } }).to_string();
    s.write_all(msg.as_bytes()).await.unwrap();
    s.shutdown().await.unwrap();
    let mut buf = Vec::new();
    tokio::time::timeout(Duration::from_secs(20), s.read_to_end(&mut buf))
        .await
        .expect("reply within 20s")
        .unwrap();
    serde_json::from_slice(&buf).unwrap()
}

#[test]
fn operation_grammar_is_a_relative_safe_path() {
    for op in [
        "chat",
        "chat/completions",
        "embeddings",
        "v1/chat/completions",
        "a-b_c.d/e",
    ] {
        assert!(valid_operation(op), "{op} must be valid");
    }
    for op in [
        "",
        " ",
        "/chat",
        "chat/",
        "a//b",
        ".",
        "..",
        "a/../b",
        "a/./b",
        "chat completions",
        "chat\r\n",
        "op?x=1",
        "op#f",
        "é",
        "a\\b",
    ] {
        assert!(!valid_operation(op), "{op:?} must be invalid");
    }
    // The header-name guard stays stricter than the op grammar: no `/`.
    assert!(safe_token("X-Api-Key") && !safe_token("chat/completions"));
}

#[tokio::test]
async fn spawn_rejects_an_invalid_allowlist_entry() {
    for ops in [["/v1/chat"], ["chat/"], ["../chat"], ["chat, embed"]] {
        let err = spawn_broker(cfg("http://127.0.0.1:9", &ops), &tmp("bad"), "a", "t")
            .await
            .err()
            .expect("invalid op must be refused");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("safe path token"), "{err}");
    }
}

#[test]
fn narrowing_intersects_the_operator_list_with_the_effective_ops() {
    let c = cfg("http://127.0.0.1:9", &["chat/completions", "embeddings"]);
    let eff: BTreeSet<String> = ["chat/completions".to_string()].into_iter().collect();
    let narrowed = narrow_to_policy(c.clone(), &eff);
    assert_eq!(narrowed.allowed_operations, vec!["chat/completions"]);
    // Unrelated fields are untouched; an empty effective set disables all.
    assert_eq!(narrowed.upstream_url, c.upstream_url);
    assert_eq!(narrowed.credential_value, c.credential_value);
    let none = narrow_to_policy(c, &BTreeSet::new());
    assert!(none.allowed_operations.is_empty());
    // Order of the operator list is preserved (audit readability).
    let two = narrow_to_policy(
        cfg("http://127.0.0.1:9", &["embeddings", "chat/completions"]),
        &eff,
    );
    assert_eq!(two.allowed_operations, vec!["chat/completions"]);
}

#[tokio::test]
async fn slash_ops_join_the_upstream_base_and_the_credential_rides_upstream_only() {
    let (port, recorded) = spawn_provider(vec![ok_json(
        r#"{"choices":[{"message":{"content":"echo: hi"}}]}"#,
    )])
    .await;
    let dir = tmp("slash");
    let upstream = format!("http://127.0.0.1:{port}/v1/");
    let h = spawn_broker(
        cfg(&upstream, &["chat/completions", "embeddings"]),
        &dir,
        "agent-x",
        "att-1",
    )
    .await
    .unwrap();
    let ok = ask(&h.socket_path, "chat/completions").await;
    assert_eq!(ok["ok"], true, "{ok}");
    assert_eq!(ok["body"]["choices"][0]["message"]["content"], "echo: hi");
    assert!(ok["body"].is_object(), "a JSON body stays a JSON object");
    let head = recorded.lock().unwrap()[0].clone();
    let mut lines = head.lines();
    assert_eq!(lines.next(), Some("POST /v1/chat/completions HTTP/1.1"));
    let headers: Vec<&str> = lines.collect();
    assert!(
        headers.contains(&"Authorization: Bearer canary-SECRET"),
        "{headers:?}"
    );
    assert!(
        headers.contains(&"X-Init-Pro-Op: chat/completions"),
        "{headers:?}"
    );
    assert!(
        headers.contains(&"Content-Type: application/json"),
        "{headers:?}"
    );
    // The sandbox-facing reply carries the body only — never the credential.
    assert!(!ok.to_string().contains("canary-SECRET"));
    // Base without a trailing slash joins the same way.
    let denied = ask(&h.socket_path, "evil").await;
    assert_eq!(denied["error"], "operation not allowlisted: evil");
    h.revoke().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_base_without_trailing_slash_joins_the_same_way() {
    let (port, recorded) = spawn_provider(vec![ok_json("{}")]).await;
    let dir = tmp("base");
    let h = spawn_broker(
        cfg(&format!("http://127.0.0.1:{port}/v1"), &["embeddings"]),
        &dir,
        "a",
        "t",
    )
    .await
    .unwrap();
    ask(&h.socket_path, "embeddings").await;
    assert_eq!(
        recorded.lock().unwrap()[0].lines().next(),
        Some("POST /v1/embeddings HTTP/1.1")
    );
    h.revoke().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn chunked_upstream_replies_are_dechunked_before_decoding() {
    let body = r#"{"id":"chatcmpl-1","choices":[{"index":0,"message":{"role":"assistant","content":"echo: chunked reply"}}],"usage":{"prompt_tokens":1,"completion_tokens":2,"total_tokens":3}}"#;
    let (port, _) = spawn_provider(vec![chunked(body, 7)]).await;
    let dir = tmp("chunked");
    let h = spawn_broker(
        cfg(&format!("http://127.0.0.1:{port}"), &["chat/completions"]),
        &dir,
        "a",
        "t",
    )
    .await
    .unwrap();
    let ok = ask(&h.socket_path, "chat/completions").await;
    assert_eq!(ok["ok"], true, "{ok}");
    // De-chunked AND parsed: an object, not the raw chunk framing string.
    assert_eq!(
        ok["body"]["choices"][0]["message"]["content"],
        "echo: chunked reply"
    );
    assert_eq!(ok["body"]["usage"]["total_tokens"], 3);
    h.revoke().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn oversized_upstream_replies_are_an_explicit_error() {
    let huge = "x".repeat(9 * 1024 * 1024);
    let (port, _) = spawn_provider(vec![ok_json(&huge)]).await;
    let dir = tmp("cap");
    let h = spawn_broker(
        cfg(&format!("http://127.0.0.1:{port}"), &["chat/completions"]),
        &dir,
        "a",
        "t",
    )
    .await
    .unwrap();
    let reply = ask(&h.socket_path, "chat/completions").await;
    assert_eq!(reply["ok"], false, "{reply}");
    assert!(reply["error"].as_str().unwrap().contains("cap"), "{reply}");
    assert!(
        !reply.to_string().contains("xxxxxxx"),
        "no partial body leaks"
    );
    h.revoke().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn upstream_failures_map_to_secret_free_errors() {
    let (port, _) = spawn_provider(vec![
        "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nnot-a-chunk".to_string(),
        "garbage without a blank line".to_string(),
    ])
    .await;
    let dir = tmp("fail");
    let h = spawn_broker(
        cfg(&format!("http://127.0.0.1:{port}"), &["chat/completions"]),
        &dir,
        "a",
        "t",
    )
    .await
    .unwrap();
    let unauthorized = ask(&h.socket_path, "chat/completions").await;
    assert_eq!(unauthorized["error"], "upstream error: status 401");
    let bad_chunk = ask(&h.socket_path, "chat/completions").await;
    assert_eq!(
        bad_chunk["error"],
        "upstream unavailable: malformed chunked body"
    );
    let malformed = ask(&h.socket_path, "chat/completions").await;
    assert_eq!(
        malformed["error"],
        "upstream unavailable: malformed response"
    );
    for reply in [unauthorized, bad_chunk, malformed] {
        assert!(!reply.to_string().contains("canary-SECRET"));
    }
    h.revoke().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_narrowed_broker_refuses_what_the_spec_removed_without_egress() {
    let (port, recorded) = spawn_provider(vec![ok_json("{}")]).await;
    let dir = tmp("narrowed");
    let eff: BTreeSet<String> = ["chat/completions".to_string()].into_iter().collect();
    let narrowed = narrow_to_policy(
        cfg(
            &format!("http://127.0.0.1:{port}"),
            &["chat/completions", "embeddings"],
        ),
        &eff,
    );
    let h = spawn_broker(narrowed, &dir, "agent-x", "att-9")
        .await
        .unwrap();
    let denied = ask(&h.socket_path, "embeddings").await;
    assert_eq!(
        denied,
        json!({ "ok": false, "error": "operation not allowlisted: embeddings" })
    );
    assert!(
        recorded.lock().unwrap().is_empty(),
        "deny never reached the provider"
    );
    ask(&h.socket_path, "chat/completions").await;
    assert_eq!(recorded.lock().unwrap().len(), 1);
    h.revoke().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// SA9a regression: the runner connects from INSIDE the sandbox as an
/// unprivileged uid, and connect(2) on a Unix socket needs write on the
/// socket inode. A freshly bound socket keeps the umask default (no
/// group/other write) -> the hardened runner could only ever see
/// `Permission denied (os error 13)`. The dir itself must stay 0o700.
#[tokio::test]
async fn the_attempt_socket_is_writable_by_the_sandbox_uid() {
    let dir = tmp("socket-mode");
    let h = spawn_broker(
        cfg("http://127.0.0.1:9", &["chat/completions"]),
        &dir,
        "a",
        "t",
    )
    .await
    .unwrap();
    let mode = std::fs::metadata(&h.socket_path)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        mode, 0o666,
        "socket must be connectable by any uid (umask-proof)"
    );
    assert_eq!(
        mode & 0o006,
        0o006,
        "group/other write bit is what connect(2) needs"
    );
    let dir_mode = std::fs::metadata(dir.join("run").join("agent-broker"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode, 0o700, "the host-side dir stays root-private");
    // The exposed socket still answers exactly as before.
    let denied = ask(&h.socket_path, "embeddings").await;
    assert_eq!(
        denied,
        json!({ "ok": false, "error": "operation not allowlisted: embeddings" })
    );
    h.revoke().await;
    let _ = std::fs::remove_dir_all(&dir);
}
