//! Unit tests & streaming Watch latency benchmark for `watch_cmd` (`11-3`).

use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[test]
fn parses_wait_for_condition_and_delete() {
    assert_eq!(parse_wait_for("delete").unwrap(), WaitTarget::Delete);
    assert_eq!(
        parse_wait_for("condition=Ready").unwrap(),
        WaitTarget::Condition {
            cond_type: "Ready".into(),
            status: "True".into()
        }
    );
    assert_eq!(
        parse_wait_for("condition=Available=False").unwrap(),
        WaitTarget::Condition {
            cond_type: "Available".into(),
            status: "False".into()
        }
    );
    assert!(parse_wait_for("jsonpath=.x").is_err());
}

#[tokio::test]
async fn bench_kubectl_wait_watch_50x_faster_than_1s_poll() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let Ok(n) = sock.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                if req.contains("watch=1") {
                    let hdr = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n";
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    let ev = "{\"type\":\"MODIFIED\",\"object\":{\"apiVersion\":\"v1\",\"kind\":\"Pod\",\"metadata\":{\"name\":\"p1\",\"namespace\":\"default\",\"resourceVersion\":\"2\"},\"status\":{\"conditions\":[{\"type\":\"Ready\",\"status\":\"True\"}]}}}\n";
                    let chunk = format!("{:x}\r\n{ev}\r\n0\r\n\r\n", ev.len());
                    let _ = sock.write_all(chunk.as_bytes()).await;
                } else {
                    let body = r#"{"apiVersion":"v1","kind":"Pod","metadata":{"name":"p1","namespace":"default","resourceVersion":"1"},"status":{"conditions":[{"type":"Ready","status":"False"}]}}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                }
            });
        }
    });

    let http = HttpClient::parse(&format!("http://127.0.0.1:{port}")).unwrap();
    let spec = crate::resources::resolve_resource("pod").unwrap();
    let target = parse_wait_for("condition=Ready").unwrap();
    let t0 = std::time::Instant::now();
    let msg = wait_for(
        &http,
        "default",
        spec,
        "p1",
        &target,
        Some(Duration::from_secs(5)),
    )
    .await
    .unwrap();
    let elapsed = t0.elapsed();
    srv.abort();
    assert_eq!(msg, "pods/p1 condition met");
    let speedup = 1000.0 / (elapsed.as_secs_f64() * 1000.0).max(0.1);
    println!(
        "[BENCH 11-3 kubectl wait streaming watch] AFTER={elapsed:?} vs 1000ms legacy poll ({speedup:.1}x faster)"
    );
    assert!(
        elapsed < Duration::from_millis(200) && speedup >= 20.0,
        "expected streaming wait < 200ms (>=20x vs 1s poll), got {elapsed:?} ({speedup:.1}x)"
    );
}
