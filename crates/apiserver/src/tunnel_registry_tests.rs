//! Unit tests for the reverse relay tunnel REGISTRY state machine
//! (`tunnel_registry.rs`, TODO **T4.5**, decisions **Q65/Q31**): the park
//! credential checks (A8 + S53 review P1-③ -- an unknown node or a wrong
//! token never seats a park nor grows the map, `check_park_token` is
//! seat-free, `register` rotates ONE active value, `complete_checked`
//! fails closed before the id lookup) and the `forget` teardown. Split out
//! of `tunnel_registry.rs` for the 800-line cap (the `authz_tests` /
//! `service_ip_tests` precedent); the relay handoff / timeout / leak tests
//! live in `tunnel_relay_tests.rs`.

use crate::kubelet_hop::KubeletReply;
use crate::tunnel_registry::{TunnelAuthError, TunnelRegistry};
use crate::tunnel_wire::RelayResponse;

fn reply(code: u16, body: &str) -> KubeletReply {
    KubeletReply {
        code,
        content_type: Some("text/plain".to_string()),
        body: body.as_bytes().to_vec(),
    }
}

/// A8 regression: `park_checked` used to `or_default()` the node entry
/// BEFORE the token check, so an unauthenticated park with a random node
/// name grew the map forever. An unknown node must leave no trace.
#[test]
fn park_checked_with_unknown_node_leaves_no_entry() {
    let reg = TunnelRegistry::new_shared();
    for name in ["ghost-1", "ghost-2", "../../etc", ""] {
        assert!(
            matches!(
                reg.park_checked(name, Some("x")),
                Err(TunnelAuthError::InvalidParkToken)
            ),
            "an unknown node must fail closed"
        );
    }
    assert_eq!(
        reg.len(),
        0,
        "no node entry may be created by a failed park"
    );
    assert!(!reg.is_live("ghost-1"));
}

/// A8: a registered node whose token does not match is rejected the same
/// way, and its (single) entry is neither duplicated nor re-seated.
#[test]
fn park_checked_with_a_wrong_token_does_not_seat_or_grow() {
    let reg = TunnelRegistry::new_shared();
    let tok = reg.register("n1");
    assert!(matches!(
        reg.park_checked("n1", Some("not-the-token")),
        Err(TunnelAuthError::InvalidParkToken)
    ));
    assert!(matches!(
        reg.park_checked("n1", None),
        Err(TunnelAuthError::InvalidParkToken)
    ));
    assert_eq!(reg.len(), 1);
    assert!(!reg.is_live("n1"), "a rejected park must not go live");
    // The genuine credential still seats.
    assert!(reg.park_checked("n1", Some(&tok)).is_ok());
    assert!(reg.is_live("n1"));
}

/// A8: `forget` drops a node's tunnel state -- its token dies with the
/// Node object, so a stale credential cannot re-park afterwards.
#[test]
fn forget_drops_the_node_tunnel_state() {
    let reg = TunnelRegistry::new_shared();
    let tok = reg.register("n1");
    assert!(reg.park_checked("n1", Some(&tok)).is_ok());
    assert!(reg.is_live("n1"));
    reg.forget("n1");
    assert_eq!(reg.len(), 0);
    assert!(!reg.is_live("n1"));
    // The pre-forget token is dead: the entry (and its parkToken) is gone.
    assert!(matches!(
        reg.park_checked("n1", Some(&tok)),
        Err(TunnelAuthError::InvalidParkToken)
    ));
    assert_eq!(
        reg.len(),
        0,
        "a rejected re-park must not resurrect the entry"
    );
    // Idempotent on an unknown node.
    reg.forget("n1");
    assert_eq!(reg.len(), 0);
    // Unrelated nodes are untouched.
    reg.register("n2");
    reg.forget("n1");
    assert_eq!(reg.len(), 1);
}

// ---------------------------------------- S53 / Q65 review P1-③ ---

#[test]
fn register_rotates_single_active_token() {
    let reg = TunnelRegistry::new_shared();
    let first = reg.register("n1");
    let second = reg.register("n1");
    for tok in [&first, &second] {
        assert_eq!(tok.len(), 32, "128-bit hex: {tok}");
        assert!(
            tok.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')),
            "lowercase hex: {tok}"
        );
    }
    assert_ne!(first, second, "every register rotates the token");
    // Single active value: the OLD token now fails park_checked.
    assert!(matches!(
        reg.park_checked("n1", Some(&first)),
        Err(TunnelAuthError::InvalidParkToken)
    ));
    assert!(!reg.is_live("n1"), "a rejected park must not seat");
    reg.park_checked("n1", Some(&second)).unwrap();
    assert!(reg.is_live("n1"));
}

#[test]
fn park_rejects_missing_and_wrong_token() {
    let reg = TunnelRegistry::new_shared();
    let tok = reg.register("n1");
    // Missing (None) and mismatched are deliberately indistinguishable.
    assert!(matches!(
        reg.park_checked("n1", None),
        Err(TunnelAuthError::InvalidParkToken)
    ));
    assert!(matches!(
        reg.park_checked("n1", Some("wrong")),
        Err(TunnelAuthError::InvalidParkToken)
    ));
    // Never-registered node: the Default entry carries an empty token.
    assert!(matches!(
        reg.park_checked("n2", Some("anything")),
        Err(TunnelAuthError::InvalidParkToken)
    ));
    // Cross-node credential: n2's token does not open n1's seat.
    let tok2 = reg.register("n2");
    assert!(matches!(
        reg.park_checked("n1", Some(&tok2)),
        Err(TunnelAuthError::InvalidParkToken)
    ));
    assert!(!reg.is_live("n1"), "rejected parks must not seat");
    assert!(!reg.is_live("n2"));
    // The node's own token still seats after the rejections above.
    drop(reg.park_checked("n1", Some(&tok)).unwrap());
}

#[tokio::test]
async fn complete_rejects_missing_and_wrong_token() {
    // Needs a live pending: park + submit (the `handoff_roundtrip`
    // flow), then exercise the agent-side completion checks.
    let reg = TunnelRegistry::new_shared();
    let tok = reg.register("n1");
    let park = reg.park_checked("n1", Some(&tok)).unwrap();

    let reg_agent = reg.clone();
    let tok_agent = tok.clone();
    let agent = tokio::spawn(async move {
        let request = park.rx.await.expect("parked poll receives request");
        // Missing and mismatched credentials are rejected and must NOT
        // resolve the waiter (the submit below would then observe the
        // "bad" body instead of "ok").
        assert_eq!(
            reg_agent.complete_checked(
                "n1",
                &request.id,
                None,
                RelayResponse::from_reply(&reply(200, "bad"))
            ),
            Err(TunnelAuthError::InvalidParkToken)
        );
        assert_eq!(
            reg_agent.complete_checked(
                "n1",
                &request.id,
                Some("wrong"),
                RelayResponse::from_reply(&reply(200, "bad"))
            ),
            Err(TunnelAuthError::InvalidParkToken)
        );
        // Cross-node credential: n2's token cannot resolve n1's waiter.
        let tok2 = reg_agent.register("n2");
        assert_eq!(
            reg_agent.complete_checked(
                "n1",
                &request.id,
                Some(&tok2),
                RelayResponse::from_reply(&reply(200, "bad"))
            ),
            Err(TunnelAuthError::InvalidParkToken)
        );
        // The valid token resolves it.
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
        .submit("n1", "GET", "/pods/u/containers/c/log", None, None)
        .await
        .expect("relayed reply");
    // The waiter saw ONLY the valid token's response: the rejected
    // attempts never resolved it (otherwise the body would be "bad").
    assert_eq!(got.code, 200);
    assert_eq!(got.body, b"ok");
    agent.await.unwrap();
}

/// Review fix (Item 1): `check_park_token` is the seat-free ownership
/// check `tunnel/next` runs BEFORE the `?dryRun=All` guard. It must prove
/// the credential exactly like `park_checked` (unknown node / missing /
/// mismatched token -> the same `InvalidParkToken`) while touching NOTHING:
/// no entry is created, an existing entry is neither seated nor bumped to a
/// new generation, and liveness is unchanged (a dry-run long-poll must not
/// replace the agent's live poll with a dead seat).
#[test]
fn check_park_token_is_seat_free() {
    let reg = TunnelRegistry::new_shared();
    // Unknown node: fails closed and leaves no trace (A8).
    assert!(matches!(
        reg.check_park_token("ghost", Some("x")),
        Err(TunnelAuthError::InvalidParkToken)
    ));
    assert_eq!(reg.len(), 0, "a seat-free check must not create an entry");

    let tok = reg.register("n1");
    assert!(matches!(
        reg.check_park_token("n1", None),
        Err(TunnelAuthError::InvalidParkToken)
    ));
    assert!(matches!(
        reg.check_park_token("n1", Some("not-the-token")),
        Err(TunnelAuthError::InvalidParkToken)
    ));
    assert!(reg.check_park_token("n1", Some(&tok)).is_ok());
    assert!(!reg.is_live("n1"), "a passed check must not seat a park");

    // A live park is left exactly as it was: still live, and its
    // generation was NOT bumped (a `park_checked` moves it) -- the
    // pre-check generation still unparks the seat.
    let park = reg.park_checked("n1", Some(&tok)).unwrap();
    let before = park.generation;
    assert!(reg.check_park_token("n1", Some(&tok)).is_ok());
    assert!(reg.is_live("n1"), "the live seat must survive the check");
    reg.unpark("n1", before);
    assert!(!reg.is_live("n1"), "the check must not bump the generation");
    assert_eq!(reg.pending_len("n1"), 0);
}
