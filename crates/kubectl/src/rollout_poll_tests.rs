//! Async tests for [`crate::rollout::rollout_status`] (T3.1b, Q21).
//!
//! Exercises the real poll loop over the real HTTP client against a tiny
//! canned in-process TCP server — no external dependencies, matching the
//! Exercised only via `#[cfg(test)] mod rollout_poll_tests;` in lib.rs.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use crate::http::HttpClient;
use crate::rollout::{rollout_status, Outcome, TIMEOUT_MSG};

/// Serve `next()` (a full HTTP/1.1 response) once per accepted connection
/// on an ephemeral port; return that port.
async fn serve<F>(mut next: F) -> u16
where
    F: FnMut() -> String + Send + 'static,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let response = next();
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                // Drain the request head, then answer and close (the client
                // asked for Connection: close).
                loop {
                    match sock.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                    }
                }
                let _ = sock.write_all(response.as_bytes()).await;
            });
        }
    });
    port
}

fn http_response(status: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn deployment_body(name: &str, spec_replicas: u64, status: serde_json::Value) -> String {
    let dep = serde_json::json!({
        "apiVersion": "apps/v1",
        "kind": "Deployment",
        "metadata": {"name": name, "namespace": "default", "generation": 1},
        "spec": {"replicas": spec_replicas},
        "status": status,
    });
    serde_json::to_string(&dep).unwrap()
}

fn client(port: u16) -> HttpClient {
    HttpClient::parse(&format!("http://127.0.0.1:{port}")).unwrap()
}

fn not_found() -> String {
    http_response(
        "404 Not Found",
        "{\"kind\":\"Status\",\"reason\":\"NotFound\",\"message\":\"deployments \\\"missing\\\" not found\"}",
    )
}

fn waiting_dep() -> String {
    http_response(
        "200 OK",
        &deployment_body(
            "r",
            2,
            serde_json::json!({"observedGeneration": 1, "replicas": 2, "updatedReplicas": 1, "availableReplicas": 1}),
        ),
    )
}

fn rolled_out_dep() -> String {
    http_response(
        "200 OK",
        &deployment_body(
            "r",
            2,
            serde_json::json!({"observedGeneration": 1, "replicas": 2, "updatedReplicas": 2, "availableReplicas": 2}),
        ),
    )
}

#[tokio::test]
async fn rollout_status_not_found_is_failure() {
    let port = serve(not_found).await;
    match rollout_status(&client(port), "default", "missing", None).await {
        Outcome::Failure(m) => assert_eq!(
            m,
            "Error from server (NotFound): deployments \"missing\" not found"
        ),
        other => panic!("expected Failure, got {other:?}"),
    }
}

#[tokio::test]
async fn rollout_status_success_on_first_poll() {
    let port = serve(rolled_out_dep).await;
    match rollout_status(&client(port), "default", "r", None).await {
        Outcome::Success(m) => assert_eq!(m, "deployment \"r\" successfully rolled out"),
        other => panic!("expected Success, got {other:?}"),
    }
}

#[tokio::test]
async fn rollout_status_converges_over_polls() {
    let seen = AtomicUsize::new(0);
    let port = serve(move || {
        if seen.fetch_add(1, Ordering::SeqCst) == 0 {
            waiting_dep()
        } else {
            rolled_out_dep()
        }
    })
    .await;
    match rollout_status(&client(port), "default", "r", Some(Duration::from_secs(10))).await {
        Outcome::Success(m) => assert_eq!(m, "deployment \"r\" successfully rolled out"),
        other => panic!("expected Success, got {other:?}"),
    }
}

#[tokio::test]
async fn rollout_status_overall_timeout_is_timeout() {
    let port = serve(waiting_dep).await;
    match rollout_status(
        &client(port),
        "default",
        "r",
        Some(Duration::from_millis(400)),
    )
    .await
    {
        Outcome::Timeout(m) => assert_eq!(m, TIMEOUT_MSG),
        other => panic!("expected Timeout, got {other:?}"),
    }
}

#[tokio::test]
async fn rollout_status_zero_timeout_polls_once() {
    let port = serve(waiting_dep).await;
    match rollout_status(&client(port), "default", "r", Some(Duration::ZERO)).await {
        Outcome::Timeout(m) => assert_eq!(m, TIMEOUT_MSG),
        other => panic!("expected Timeout (single attempt), got {other:?}"),
    }
}

#[tokio::test]
async fn rollout_status_connection_refused_is_failure() {
    // Bind then drop an ephemeral port so nothing is listening on it.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    match rollout_status(&client(port), "default", "r", None).await {
        Outcome::Failure(m) => assert!(m.contains("was refused"), "message: {m}"),
        other => panic!("expected Failure, got {other:?}"),
    }
}

/// Spawn a minimal HTTP/1.1 server supporting both single-object GET and
/// chunked NDJSON `?watch=1` streaming (matching `apiserver::do_watch`).
async fn serve_watchable_rollout(
    ready_notify: std::sync::Arc<tokio::sync::Notify>,
    ready_flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    first_get_notify: std::sync::Arc<tokio::sync::Notify>,
) -> (u16, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let ready_notify = ready_notify.clone();
            let ready_flag = ready_flag.clone();
            let first_get_notify = first_get_notify.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let Ok(n) = stream.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let waiting_json = serde_json::json!({
                    "apiVersion": "apps/v1",
                    "kind": "Deployment",
                    "metadata": {"name": "r", "namespace": "default", "generation": 1, "resourceVersion": "1"},
                    "spec": {"replicas": 2},
                    "status": {"observedGeneration": 1, "replicas": 2, "updatedReplicas": 1, "availableReplicas": 1}
                })
                .to_string();
                let ready_json = serde_json::json!({
                    "apiVersion": "apps/v1",
                    "kind": "Deployment",
                    "metadata": {"name": "r", "namespace": "default", "generation": 1, "resourceVersion": "2"},
                    "spec": {"replicas": 2},
                    "status": {"observedGeneration": 1, "replicas": 2, "updatedReplicas": 2, "availableReplicas": 2}
                })
                .to_string();

                if first_line.contains("watch=1") {
                    let hdr = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                    if stream.write_all(hdr.as_bytes()).await.is_err() {
                        return;
                    }
                    let _ = stream.flush().await;
                    if !ready_flag.load(Ordering::SeqCst) {
                        ready_notify.notified().await;
                    }
                    let line = format!("{{\"type\":\"MODIFIED\",\"object\":{ready_json}}}\n");
                    let chunk = format!("{:x}\r\n{line}\r\n0\r\n\r\n", line.len());
                    let _ = stream.write_all(chunk.as_bytes()).await;
                    let _ = stream.flush().await;
                } else {
                    first_get_notify.notify_one();
                    let body = if ready_flag.load(Ordering::SeqCst) {
                        &ready_json
                    } else {
                        &waiting_json
                    };
                    let resp = http_response("200 OK", body);
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.flush().await;
                }
            });
        }
    });
    (port, handle)
}

#[tokio::test]
#[ignore]
async fn bench_kubectl_rollout_watch_vs_poll() {
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    use std::time::Instant;

    let trials = 10usize;
    let flip_delay = Duration::from_millis(20);
    let mut total_lag_ms = 0.0f64;
    let mut total_wall_ms = 0.0f64;

    for _ in 0..trials {
        let ready_notify = Arc::new(tokio::sync::Notify::new());
        let ready_flag = Arc::new(AtomicBool::new(false));
        let first_get_notify = Arc::new(tokio::sync::Notify::new());
        let (port, srv) = serve_watchable_rollout(
            ready_notify.clone(),
            ready_flag.clone(),
            first_get_notify.clone(),
        )
        .await;

        let flipped_at = Arc::new(std::sync::Mutex::new(None::<Instant>));
        let flipped_at_bg = flipped_at.clone();
        let ready_flag_bg = ready_flag.clone();
        let ready_notify_bg = ready_notify.clone();
        let flipper = tokio::spawn(async move {
            first_get_notify.notified().await;
            tokio::time::sleep(flip_delay).await;
            *flipped_at_bg.lock().unwrap() = Some(Instant::now());
            ready_flag_bg.store(true, Ordering::SeqCst);
            ready_notify_bg.notify_waiters();
        });

        let t0 = Instant::now();
        let out = rollout_status(&client(port), "default", "r", Some(Duration::from_secs(5))).await;
        let done_at = Instant::now();
        let _ = flipper.await;
        srv.abort();

        assert!(matches!(out, Outcome::Success(_)), "got {out:?}");
        let flip_t = flipped_at.lock().unwrap().expect("flipper ran");
        let lag = done_at.saturating_duration_since(flip_t);
        total_lag_ms += lag.as_secs_f64() * 1000.0;
        total_wall_ms += t0.elapsed().as_secs_f64() * 1000.0;
    }

    println!(
        "BENCH_JSON: {{\"bench\":\"kubectl_rollout_watch_vs_poll\",\"trials\":{trials},\"avg_detect_lag_ms\":{:.3},\"total_detect_lag_ms\":{:.3},\"total_wall_ms\":{:.3}}}",
        total_lag_ms / trials as f64,
        total_lag_ms,
        total_wall_ms
    );
}

#[tokio::test]
async fn rollout_status_enforces_timeout_on_stalled_http_server() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv = tokio::spawn(async move {
        if let Ok((_stream, _)) = listener.accept().await {
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
    });
    let t0 = std::time::Instant::now();
    let out = rollout_status(
        &client(port),
        "default",
        "stalled",
        Some(Duration::from_millis(80)),
    )
    .await;
    let elapsed = t0.elapsed();
    srv.abort();
    assert!(
        matches!(out, Outcome::Timeout(ref m) if m == TIMEOUT_MSG),
        "got {out:?}"
    );
    assert!(
        elapsed < Duration::from_millis(500),
        "stalled server broke --timeout: elapsed={elapsed:?}"
    );
}

#[tokio::test]
async fn rollout_status_watch_handles_deleted_event() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let Ok(n) = stream.read(&mut buf).await else {
                    return;
                };
                let first = String::from_utf8_lossy(&buf[..n]);
                let dep = serde_json::json!({
                    "apiVersion": "apps/v1",
                    "kind": "Deployment",
                    "metadata": {"name": "gone", "namespace": "default", "generation": 1, "resourceVersion": "5"},
                    "spec": {"replicas": 2},
                    "status": {"observedGeneration": 1, "replicas": 2, "updatedReplicas": 1, "availableReplicas": 1}
                }).to_string();
                if first.lines().next().unwrap_or("").contains("watch=1") {
                    let hdr = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                    let _ = stream.write_all(hdr.as_bytes()).await;
                    let line = format!("{{\"type\":\"DELETED\",\"object\":{dep}}}\n");
                    let chunk = format!("{:x}\r\n{line}\r\n0\r\n\r\n", line.len());
                    let _ = stream.write_all(chunk.as_bytes()).await;
                    let _ = stream.flush().await;
                } else {
                    let resp = http_response("200 OK", &dep);
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.flush().await;
                }
            });
        }
    });
    let out = rollout_status(
        &client(port),
        "default",
        "gone",
        Some(Duration::from_secs(2)),
    )
    .await;
    srv.abort();
    match out {
        Outcome::Failure(m) => assert!(m.contains("NotFound") && m.contains("gone"), "got {m}"),
        other => panic!("expected NotFound Failure, got {other:?}"),
    }
}
