//! Unit tests for the reverse relay HANDOFF (`TunnelRegistry::submit`,
//! `tunnel_registry.rs`, TODO **T4.5**, decisions **Q65/Q31**): one request
//! per parked long-poll (Q31), the relay SLA timeout, the cancelled-submit
//! Drop guard, the generation-guarded unpark, dead-park self-heal and the
//! failed-handoff leak regression. Split out of `tunnel_registry.rs` for
//! the 800-line cap (the `authz_tests` / `service_ip_tests` precedent);
//! the park-credential state-machine tests live in
//! `tunnel_registry_tests.rs`.

use std::time::Duration;

use crate::kubelet_hop::KubeletReply;
use crate::tunnel_registry::TunnelRegistry;
use crate::tunnel_wire::RelayResponse;

fn reply(code: u16, body: &str) -> KubeletReply {
    KubeletReply {
        code,
        content_type: Some("text/plain".to_string()),
        body: body.as_bytes().to_vec(),
    }
}

#[tokio::test]
async fn not_live_without_parked_poll() {
    let reg = TunnelRegistry::new_shared();
    assert!(!reg.is_live("n1"));
    let err = reg
        .submit("n1", "GET", "/pods/u/containers/c/log", None, None)
        .await
        .unwrap_err();
    assert!(
        err.contains("not live") || err.contains("no tunnel"),
        "{err}"
    );
}

#[tokio::test]
async fn handoff_roundtrip() {
    let reg = TunnelRegistry::new_shared();
    let tok = reg.register("n1");
    let park = reg.park_checked("n1", Some(&tok)).unwrap();
    assert!(reg.is_live("n1"));

    // Fake agent: hold the long-poll, answer the handed-off request.
    let reg_agent = reg.clone();
    let tok_agent = tok.clone();
    let agent = tokio::spawn(async move {
        let request = park.rx.await.expect("parked poll receives request");
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/pods/uid/containers/c/exec");
        assert_eq!(
            request.headers.get("content-type").map(String::as_str),
            Some("application/json")
        );
        assert!(reg_agent
            .complete_checked(
                "n1",
                &request.id,
                Some(&tok_agent),
                RelayResponse::from_reply(&reply(200, "ok"))
            )
            .unwrap());
    });

    let got = reg
        .submit(
            "n1",
            "POST",
            "/pods/uid/containers/c/exec",
            Some("application/json"),
            Some(br#"{"command":["x"]}"#),
        )
        .await
        .expect("relayed reply");
    assert_eq!(got.code, 200);
    assert_eq!(got.body, b"ok");
    assert_eq!(got.content_type.as_deref(), Some("text/plain"));
    agent.await.unwrap();
}

#[tokio::test]
async fn relay_timeout_cleans_pending() {
    let reg = TunnelRegistry::with_relay_timeout(Duration::from_millis(50));
    let tok = reg.register("n1");
    let park = reg.park_checked("n1", Some(&tok)).unwrap();
    // Agent parks but never answers.
    let err = reg
        .submit("n1", "GET", "/pods/u/containers/c/log", None, None)
        .await
        .unwrap_err();
    assert!(err.contains("timed out"), "{err}");
    // The stale pending entry must be gone; the parked poll still holds
    // the request, so completing late is a no-op (waiter left).
    drop(park);
    assert!(!reg
        .complete_checked(
            "n1",
            "bogus",
            Some(&tok),
            RelayResponse::from_reply(&reply(200, "late"))
        )
        .unwrap());
}

#[tokio::test]
async fn cancelled_submit_cleans_pending() {
    // S53 / Q65 (review P1-②): a submit future CANCELLED before the
    // relay SLA (the HTTP caller disconnected and axum dropped the
    // handler) runs no outcome branch — the Drop guard must still
    // remove the pending responder instead of leaking it.
    let reg = TunnelRegistry::with_relay_timeout(Duration::from_secs(10));
    let tok = reg.register("n1");
    let park = reg.park_checked("n1", Some(&tok)).unwrap();
    // Outer window shorter than the relay SLA: when it elapses, the
    // timeout drops the inner submit future mid-flight.
    let cancelled = tokio::time::timeout(
        Duration::from_millis(50),
        reg.submit("n1", "GET", "/pods/u/containers/c/log", None, None),
    )
    .await;
    assert!(cancelled.is_err(), "outer timeout should win the race");
    assert_eq!(
        reg.pending_len("n1"),
        0,
        "cancelled submit leaked a pending responder"
    );
    drop(park);
}

#[tokio::test]
async fn unpark_generation_guard() {
    let reg = TunnelRegistry::new_shared();
    let tok = reg.register("n1");
    let old = reg.park_checked("n1", Some(&tok)).unwrap();
    let new = reg.park_checked("n1", Some(&tok)).unwrap(); // replaces the older poll
    reg.unpark("n1", old.generation); // stale end: must not clear `new`
    assert!(reg.is_live("n1"));
    reg.unpark("n1", new.generation);
    assert!(!reg.is_live("n1"));
}

#[tokio::test]
async fn dead_park_self_heals() {
    let reg = TunnelRegistry::new_shared();
    let tok = reg.register("n1");
    let park = reg.park_checked("n1", Some(&tok)).unwrap();
    drop(park.rx); // client vanished mid-poll
    assert!(reg.is_live("n1"), "liveness is optimistic until send");
    let err = reg
        .submit("n1", "GET", "/pods/u/containers/c/log", None, None)
        .await
        .unwrap_err();
    assert!(err.contains("handoff failed"), "{err}");
    // The stale seat was consumed: not live, and a fresh park works.
    assert!(!reg.is_live("n1"));
    let fresh = reg.park_checked("n1", Some(&tok)).unwrap();
    assert!(reg.is_live("n1"));
    drop(fresh);
}

/// Review fix (leak): the pending responder used to be inserted BEFORE
/// the handoff send, so a dead park (receiver dropped) failed the submit
/// AND left a pending entry that no response would ever clear.
#[tokio::test]
async fn failed_handoff_leaves_no_pending_entry() {
    let reg = TunnelRegistry::new_shared();
    let tok = reg.register("n1");
    let park = reg.park_checked("n1", Some(&tok)).unwrap();
    drop(park.rx); // client vanished mid-poll: the seat is dead
    let err = reg
        .submit("n1", "GET", "/pods/u/containers/c/log", None, None)
        .await
        .unwrap_err();
    assert!(err.contains("handoff failed"), "{err}");
    assert_eq!(
        reg.pending_len("n1"),
        0,
        "a failed handoff leaked a pending responder"
    );
    assert!(!reg.is_live("n1"), "the stale seat was consumed");
    // Nothing stale interferes with the NEXT relay: a fresh park
    // round-trips exactly like `handoff_roundtrip`.
    let park = reg.park_checked("n1", Some(&tok)).unwrap();
    let reg_agent = reg.clone();
    let agent = tokio::spawn(async move {
        if let Ok(request) = park.rx.await {
            reg_agent.complete(
                "n1",
                &request.id,
                RelayResponse::from_reply(&reply(200, "ok")),
            );
        }
    });
    let got = reg
        .submit("n1", "GET", "/pods/u/containers/c/log", None, None)
        .await
        .expect("relayed reply");
    assert_eq!((got.code, got.body.as_slice()), (200, b"ok".as_slice()));
    agent.await.unwrap();
}
