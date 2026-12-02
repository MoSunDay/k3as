//! T7.7 D8 (Q63) fail-closed evidence for the hardened runner's provider
//! SELECTION: the per-attempt broker socket is the only backend, so an
//! unset/blank `INIT_PRO_AGENT_BROKER` is [`BrokerError::NoBroker`] — there
//! is no `Direct` arm to fall back to — and the reason is actionable AND
//! secret-free (it travels to the Agent condition / operator logs). The
//! REAL binary's normal mode is pinned by `tests/runner_fail_closed.rs`.

use std::path::PathBuf;

use crate::broker_client::{broker_socket_from_env, BrokerError};

#[test]
fn broker_socket_selection_is_fail_closed_without_the_env() {
    // Q63: the hardened runner has NO direct provider path — an unset or
    // blank INIT_PRO_AGENT_BROKER is a hard stop (`NoBroker`), never a
    // `Direct` backend (that arm no longer exists).
    for blank in [None, Some(""), Some("   "), Some("\t")] {
        assert!(
            matches!(broker_socket_from_env(blank), Err(BrokerError::NoBroker)),
            "{blank:?} must fail closed"
        );
    }
    assert_eq!(
        broker_socket_from_env(Some(" /broker/provider.sock ")).unwrap(),
        PathBuf::from("/broker/provider.sock")
    );
}

#[test]
fn missing_broker_error_is_secret_free_and_actionable() {
    let msg = broker_socket_from_env(None).unwrap_err().to_string();
    assert!(msg.contains("INIT_PRO_AGENT_BROKER"), "{msg}");
    assert!(msg.contains("fail-closed"), "{msg}");
    assert!(msg.contains("no direct provider path"), "{msg}");
    // The reason travels to the Agent condition / operator logs: it must
    // never carry anything credential-shaped.
    for secret in ["sk-", "Bearer ", "secret", "token", "api_key", "apiKey"] {
        assert!(!msg.contains(secret), "error carries {secret:?}: {msg}");
    }
}
