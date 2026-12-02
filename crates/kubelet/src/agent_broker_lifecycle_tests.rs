//! Q63 broker lifecycle regression cases (T7.7): concurrent slow upstream
//! calls are served concurrently inside the bounded task set (the pre-fix
//! accept loop awaited each `serve_conn` inline, serializing every later
//! provider/subagent call behind one exchange), and `revoke`/`Drop` abort
//! in-flight and queued connections promptly instead of letting the broker
//! task, its config/credential and the upstream TCP stream outlive the
//! attempt. Deterministic: timings are either explicit overlaps or bounded
//! cancellation, never a race against the 120 s exchange budget.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::Notify;

use super::server::{
    MAX_CONCURRENT_CONNECTIONS, MAX_QUEUED_CONNECTIONS, REVOKE_ABORT_GRACE, REVOKE_GRACE,
};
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
    std::env::temp_dir().join(format!(
        "init-pro-broker-lifecycle-{tag}-{}",
        std::process::id()
    ))
}

fn ok_json(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{}",
        body.len(),
        body
    )
}

/// Fake loopback upstream: records each request head, then holds the reply
/// for `hold` before answering. It also reports arrival (so a test can
/// revoke exactly while an exchange is in flight) and start/finish instants
/// (so a test can prove two exchanges overlapped instead of serializing).
struct SlowProvider {
    port: u16,
    heads: Arc<Mutex<Vec<String>>>,
    starts: Arc<Mutex<Vec<Instant>>>,
    ends: Arc<Mutex<Vec<Instant>>>,
    arrived: Arc<Notify>,
}

async fn spawn_slow_provider(hold: Duration) -> SlowProvider {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let heads = Arc::new(Mutex::new(Vec::new()));
    let starts = Arc::new(Mutex::new(Vec::new()));
    let ends = Arc::new(Mutex::new(Vec::new()));
    let arrived = Arc::new(Notify::new());
    let (h, s, e, a) = (heads.clone(), starts.clone(), ends.clone(), arrived.clone());
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let (h, s, e, a) = (h.clone(), s.clone(), e.clone(), a.clone());
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let _ = stream.read_to_end(&mut buf).await; // broker half-closes
                let head = String::from_utf8_lossy(&buf);
                let head = head.split("\r\n\r\n").next().unwrap_or("").to_string();
                h.lock().unwrap().push(head);
                s.lock().unwrap().push(Instant::now());
                a.notify_one();
                tokio::time::sleep(hold).await;
                e.lock().unwrap().push(Instant::now());
                let _ = stream.write_all(ok_json("{}").as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    SlowProvider {
        port,
        heads,
        starts,
        ends,
        arrived,
    }
}

/// One sandbox-side exchange (bounded so a regression fails, not hangs).
async fn ask(socket: &Path, op: &str) -> Value {
    let mut s = UnixStream::connect(socket).await.unwrap();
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

/// Connect and send one request, keeping the stream for later assertions.
async fn in_flight_client(socket: &Path, op: &str) -> UnixStream {
    let mut s = UnixStream::connect(socket).await.unwrap();
    let msg = json!({ "op": op, "payload": {} }).to_string();
    s.write_all(msg.as_bytes()).await.unwrap();
    s.shutdown().await.unwrap();
    s
}

#[tokio::test]
async fn concurrent_slow_calls_are_not_serialized() {
    let provider = spawn_slow_provider(Duration::from_millis(500)).await;
    let upstream = format!("http://127.0.0.1:{}/v1", provider.port);
    let dir = tmp("concurrent");
    let h = spawn_broker(cfg(&upstream, &["chat/completions"]), &dir, "a", "t")
        .await
        .unwrap();

    let (first, second) = tokio::join!(
        ask(&h.socket_path, "chat/completions"),
        ask(&h.socket_path, "chat/completions"),
    );
    assert_eq!(first["ok"], true, "{first}");
    assert_eq!(second["ok"], true, "{second}");
    assert_eq!(provider.heads.lock().unwrap().len(), 2);
    let starts = provider.starts.lock().unwrap().clone();
    let ends = provider.ends.lock().unwrap().clone();
    assert_eq!(starts.len(), 2, "both exchanges reached the upstream");
    assert_eq!(ends.len(), 2);
    // The second request STARTED well before the first one FINISHED: the
    // two 500 ms upstream holds overlapped. A serialized accept loop makes
    // starts[1] >= ends[0] (overlap == 0).
    let overlap = ends[0].saturating_duration_since(starts[1]);
    assert!(
        overlap >= Duration::from_millis(200),
        "exchanges did not overlap (second start {:?}, first end {:?})",
        starts[1],
        ends[0]
    );
    h.revoke().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn revoke_during_an_inflight_call_aborts_it_and_returns_promptly() {
    let provider = spawn_slow_provider(Duration::from_secs(30)).await;
    let upstream = format!("http://127.0.0.1:{}", provider.port);
    let dir = tmp("revoke-inflight");
    let h = spawn_broker(cfg(&upstream, &["chat/completions"]), &dir, "a", "t")
        .await
        .unwrap();
    let path = h.socket_path.clone();
    let mut client = in_flight_client(&path, "chat/completions").await;
    // Park the exchange on the slow upstream first: the revoke must land
    // mid-flight, not before the connection is admitted.
    tokio::time::timeout(Duration::from_secs(5), provider.arrived.notified())
        .await
        .expect("upstream saw the request");

    let started = Instant::now();
    tokio::time::timeout(
        REVOKE_GRACE + REVOKE_ABORT_GRACE + Duration::from_secs(2),
        h.revoke(),
    )
    .await
    .expect("revoke is bounded");
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(3),
        "revoke must cancel, not wait out the exchange: {elapsed:?}"
    );

    // The in-flight sandbox connection was aborted (EOF), not left waiting
    // for the 30 s upstream reply.
    let mut buf = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), client.read_to_end(&mut buf))
        .await
        .expect("aborted connection is closed")
        .unwrap();
    assert!(!path.exists(), "the socket was unlinked");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn drop_without_revoke_also_aborts_an_inflight_call() {
    let provider = spawn_slow_provider(Duration::from_secs(30)).await;
    let upstream = format!("http://127.0.0.1:{}", provider.port);
    let dir = tmp("drop-inflight");
    let h = spawn_broker(cfg(&upstream, &["chat/completions"]), &dir, "a", "t")
        .await
        .unwrap();
    let path = h.socket_path.clone();
    let mut client = in_flight_client(&path, "chat/completions").await;
    tokio::time::timeout(Duration::from_secs(5), provider.arrived.notified())
        .await
        .expect("upstream saw the request");

    // The Drop fallback (panic/cancel path) must not leave the broker task
    // or the credential-bearing config behind either.
    drop(h);
    let mut buf = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), client.read_to_end(&mut buf))
        .await
        .expect("Drop aborts the serving task")
        .unwrap();
    assert!(!path.exists(), "Drop unlinks the socket");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_full_queue_denies_instead_of_spawning_unbounded_tasks() {
    let dir = tmp("saturated");
    // No request bodies are sent, so the admitted tasks stay parked on the
    // read budget and keep their permits; nothing ever reaches port 9.
    let h = spawn_broker(
        cfg("http://127.0.0.1:9", &["chat/completions"]),
        &dir,
        "a",
        "t",
    )
    .await
    .unwrap();
    let mut held = Vec::new();
    for _ in 0..MAX_CONCURRENT_CONNECTIONS + MAX_QUEUED_CONNECTIONS {
        held.push(UnixStream::connect(&h.socket_path).await.unwrap());
    }
    // One more connection: 8 serving + 8 queued fill the bounded set, so the
    // 17th accept is denied without spawning a task. Unix accept is FIFO, so
    // this connection can never steal a serving permit from the 16 already
    // queued ones; the generous bound only guards a loaded machine.
    let mut extra = UnixStream::connect(&h.socket_path).await.unwrap();
    let mut buf = Vec::new();
    tokio::time::timeout(Duration::from_secs(8), extra.read_to_end(&mut buf))
        .await
        .expect("the saturated connection is closed")
        .unwrap();
    let reply: Value = serde_json::from_slice(&buf).unwrap_or(Value::Null);
    assert_eq!(
        reply,
        json!({ "ok": false, "error": "broker busy" }),
        "{reply}"
    );
    // revoke aborts the 8 serving + 8 queued tasks as well.
    let path = h.socket_path.clone();
    h.revoke().await;
    assert!(!path.exists());
    drop(held);
    let _ = std::fs::remove_dir_all(&dir);
}
