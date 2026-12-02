//! Boundary regression cases for the per-attempt provider broker (T7.7,
//! Q63): loopback-only upstream parsing (no `127.evil.com` hostname bypass,
//! IPv6 `::1`/`[::1]` accepted), CR/LF/control rejection before the upstream
//! request line or headers are assembled (invalid operator config fails
//! closed), and the per-attempt socket filename keeping the complete
//! `<name>-<uid8>` disambiguating suffix so cross-namespace same-name
//! Agents cannot collide or unlink each other's socket.

use std::path::PathBuf;

use super::*;

/// Config with an explicit credential value; no operations are allowlisted.
fn cfg(url: &str, value: &str) -> BrokerConfig {
    BrokerConfig {
        upstream_url: url.to_string(),
        credential_header: "Authorization".to_string(),
        credential_value: value.to_string(),
        allowed_operations: Vec::new(),
    }
}

fn tmp(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "init-pro-broker-boundary-{tag}-{}",
        std::process::id()
    ))
}

#[test]
fn loopback_authorities_are_accepted_including_ipv6() {
    let cases = [
        ("http://127.0.0.1:9", "127.0.0.1", 9, ""),
        ("http://127.0.0.1", "127.0.0.1", 80, ""),
        ("http://localhost:8080/v1", "localhost", 8080, "/v1"),
        ("http://LOCALHOST/v1/", "localhost", 80, "/v1"),
        ("http://[::1]:8080/v1", "::1", 8080, "/v1"),
        ("http://[::1]/v1/", "::1", 80, "/v1"),
        ("http://::1/v1", "::1", 80, "/v1"),
    ];
    for (url, host, port, base) in cases {
        let up = parse_upstream(url).unwrap_or_else(|e| panic!("{url}: {e}"));
        assert_eq!(
            (up.host.as_str(), up.port, up.base.as_str()),
            (host, port, base),
            "{url}"
        );
    }
}

#[test]
fn ipv6_host_header_is_bracketed_and_ipv4_is_not() {
    let v6 = parse_upstream("http://[::1]:8080/v1").unwrap();
    assert_eq!(v6.host_header(), "[::1]");
    let v4 = parse_upstream("http://127.0.0.1:9/v1").unwrap();
    assert_eq!(v4.host_header(), "127.0.0.1");
}

#[test]
fn non_loopback_or_smuggled_authorities_are_rejected() {
    let bad = [
        "http://127.evil.com:80/v1", // the reported prefix bypass
        "http://127.0.0.1.evil.com/v1",
        "http://localhost.evil.com/v1",
        "http://10.0.0.1:80/v1",
        "http://[::]:80/v1",
        "http://[::ffff:127.0.0.1]:80/v1",
        "http://[2001:db8::1]:80/v1",
        "http://::1:8080/v1", // ambiguous unbracketed host:port
        "http://user@127.0.0.1:80/v1",
        "http://127.0.0.1@evil.com/v1",
        "https://127.0.0.1:9",
        "http://127.0.0.1:99999/v1",
        "http://127.0.0.1:abc/v1",
        "http:///v1",
    ];
    for url in bad {
        let err = parse_upstream(url)
            .err()
            .unwrap_or_else(|| panic!("{url} must be rejected"));
        assert!(err.contains("loopback"), "{url}: {err}");
    }
}

#[test]
fn ordinary_base_paths_are_accepted() {
    for (url, base) in [
        ("http://127.0.0.1:9", ""),
        ("http://127.0.0.1:9/", ""),
        ("http://127.0.0.1:9/v1", "/v1"),
        ("http://127.0.0.1:9/v1/", "/v1"),
        (
            "http://127.0.0.1:9/v1/openai/deployments",
            "/v1/openai/deployments",
        ),
        ("http://127.0.0.1:9/a%20b", "/a%20b"),
    ] {
        let up = parse_upstream(url).unwrap_or_else(|e| panic!("{url}: {e}"));
        assert_eq!(up.base, base, "{url}");
    }
}

#[test]
fn base_paths_with_control_chars_or_url_delimiters_are_rejected() {
    let bad = [
        "http://127.0.0.1:9/v1\r\nX-Injected: 1",
        "http://127.0.0.1:9/v1\n",
        "http://127.0.0.1:9/v1\x00",
        "http://127.0.0.1:9/v1\x7f",
        "http://127.0.0.1:9/v1?a=b",
        "http://127.0.0.1:9/v1#frag",
        "http://127.0.0.1:9/v1 bad",
        "http://127.0.0.1:9/v1\\evil",
        "http://127.0.0.1:9/v1/ünïcode",
    ];
    for url in bad {
        let err = parse_upstream(url)
            .err()
            .unwrap_or_else(|| panic!("{url:?} must be rejected"));
        assert!(err.contains("loopback"), "{url:?}: {err}");
    }
}

#[tokio::test]
async fn invalid_credential_values_fail_closed_before_any_socket() {
    let dir = tmp("credential");
    for value in [
        "Bearer a\r\nX-Injected: 1",
        "Bearer a\n",
        "Bearer a\r",
        "Bearer\t a",
        "Bearer\x00a",
        "Bearer\u{7f}a",
        "Bearer ä",
        "",
    ] {
        let err = spawn_broker(cfg("http://127.0.0.1:9", value), &dir, "a", "t")
            .await
            .err()
            .unwrap_or_else(|| panic!("{value:?} must fail closed"));
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{value:?}");
    }
    assert!(
        !dir.exists(),
        "an invalid config must not create the socket dir"
    );
}

#[tokio::test]
async fn injected_credential_header_name_fails_closed() {
    let dir = tmp("header");
    let mut c = cfg("http://127.0.0.1:9", "Bearer ok");
    c.credential_header = "Authorization\r\nX-Injected: 1".to_string();
    let err = spawn_broker(c, &dir, "a", "t").await.err().unwrap();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    assert!(
        !dir.exists(),
        "an invalid config must not create the socket dir"
    );
}

#[tokio::test]
async fn invalid_upstream_config_fails_closed_before_any_socket() {
    let dir = tmp("upstream");
    for url in ["http://127.evil.com:80/v1", "http://127.0.0.1:9/v1\r\nX: 1"] {
        let err = spawn_broker(cfg(url, "Bearer ok"), &dir, "a", "t")
            .await
            .err()
            .unwrap_or_else(|| panic!("{url:?} must fail closed"));
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{url:?}");
        assert!(err.to_string().contains("loopback"), "{url:?}");
    }
    assert!(
        !dir.exists(),
        "an invalid config must not create the socket dir"
    );
}

#[test]
fn sanitize_attempt_keeps_the_internal_name_uid_suffix() {
    let name = "n".repeat(48);
    let id = format!("{name}-deadbeef");
    assert_eq!(id.chars().count(), 57);
    assert_eq!(
        sanitize_attempt(&id),
        id,
        "the internal id is preserved whole"
    );
    let other = format!("{name}-cafebabe");
    assert_ne!(
        sanitize_attempt(&id),
        sanitize_attempt(&other),
        "same name + different uid must stay distinct"
    );
}

#[test]
fn sanitize_attempt_bounds_long_ids_and_keeps_the_tail() {
    let long = format!("{}-{}", "x".repeat(80), "tail1234");
    let s = sanitize_attempt(&long);
    assert_eq!(s.chars().count(), 57);
    let head = "x".repeat(48);
    assert!(s.starts_with(head.as_str()));
    assert_eq!(&s[48..49], "-");
    assert!(s.ends_with("tail1234"), "the uid tail is never truncated");
}

#[test]
fn sanitize_attempt_keeps_the_character_whitelist() {
    assert_eq!(sanitize_attempt("a b/c"), "a-b-c");
    assert_eq!(sanitize_attempt(""), "attempt");
    let long = "é/ ".repeat(40);
    let s = sanitize_attempt(&long);
    assert_eq!(s.chars().count(), 57);
    assert!(s
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')));
}

#[test]
fn socket_component_stays_within_the_unix_path_budget() {
    let id = format!("{}-deadbeef", "n".repeat(48));
    let component = sanitize_attempt(&id);
    // ASCII-only component: chars == bytes, bounded at 57 so the socket
    // path fits Linux's 107-byte `sun_path` for a normal data dir.
    assert!(component.len() <= 57);
    let socket =
        PathBuf::from("/var/lib/init-pro/run/agent-broker").join(format!("{component}.sock"));
    assert!(
        socket.as_os_str().len() < 107,
        "socket path too long: {}",
        socket.display()
    );
}

#[tokio::test]
async fn same_name_different_uid_attempts_do_not_collide_or_unlink() {
    let dir = tmp("collision");
    let name = "n".repeat(48);
    let id_a = format!("{name}-aaaaaaaa");
    let id_b = format!("{name}-bbbbbbbb");
    let a = spawn_broker(
        cfg("http://127.0.0.1:9", "Bearer ok"),
        &dir,
        "ns-a/agent",
        &id_a,
    )
    .await
    .unwrap();
    let b = spawn_broker(
        cfg("http://127.0.0.1:9", "Bearer ok"),
        &dir,
        "ns-b/agent",
        &id_b,
    )
    .await
    .unwrap();
    assert_ne!(a.socket_path, b.socket_path);
    assert!(a.socket_path.exists() && b.socket_path.exists());
    a.revoke().await;
    assert!(b.socket_path.exists(), "revoking A must not unlink B");
    b.revoke().await;
    let _ = std::fs::remove_dir_all(&dir);
}
