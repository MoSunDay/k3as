//! Probe declaration parsing cases, split out of probes.rs (file size
//! limit; the gpu_tests.rs precedent). Handler-execution and tracker
//! state-machine cases live in probes_tracker_tests.rs.

use super::*;
use serde_json::json;

#[test]
fn parse_applies_upstream_defaults() {
    let p = ProbeSpec::from_json(&json!({"httpGet": {"path": "/z"}}));
    assert_eq!(
        p.handler,
        ProbeHandler::HttpGet(HttpGetSpec {
            path: "/z".into(),
            port: 80
        })
    );
    assert!(!p.is_invalid());
    assert_eq!(
        (p.initial_delay_seconds, p.period_seconds, p.timeout_seconds),
        (0, 10, 1)
    );
    assert_eq!((p.failure_threshold, p.success_threshold), (3, 1));
    let p = ProbeSpec::from_json(&json!({"httpGet": {"port": 9}}));
    assert_eq!(
        p.handler,
        ProbeHandler::HttpGet(HttpGetSpec {
            path: "/".into(),
            port: 9
        })
    );
}

/// Tri-state declaration reader (G62): absent/null = undeclared, a
/// well-formed object = supported, anything malformed = declared + invalid.
#[test]
fn parse_declared_is_tri_state() {
    assert!(ProbeSpec::parse_declared(None).is_none(), "absent");
    assert!(
        ProbeSpec::parse_declared(Some(&Value::Null)).is_none(),
        "explicit null is equivalent to absent"
    );
    let ok = ProbeSpec::parse_declared(Some(&json!({"httpGet": {"port": 1}}))).unwrap();
    assert!(!ok.is_invalid());
    let bad = ProbeSpec::parse_declared(Some(&json!({"grpc": {"port": 1}}))).unwrap();
    assert!(bad.is_invalid(), "declared but unsupported stays declared");
    assert!(bad.invalid_reason().unwrap().contains("unsupported"));
}

/// G62: a 0 / negative / non-numeric / overflowing knob is a malformed
/// declaration, never silently clamped into something that runs.
#[test]
fn parse_marks_malformed_knobs_invalid() {
    for v in [
        json!({"httpGet": {"path": "/z"}, "periodSeconds": 0}),
        json!({"httpGet": {"path": "/z"}, "timeoutSeconds": 0}),
        json!({"httpGet": {"path": "/z"}, "failureThreshold": 0}),
        json!({"httpGet": {"path": "/z"}, "successThreshold": 0}),
        json!({"httpGet": {"path": "/z"}, "periodSeconds": -1}),
        json!({"httpGet": {"path": "/z"}, "periodSeconds": "fast"}),
        json!({"httpGet": {"path": "/z"}, "initialDelaySeconds": -1}),
        json!({"httpGet": {"path": "/z"}, "periodSeconds": u64::MAX}),
    ] {
        let p = ProbeSpec::from_json(&v);
        assert!(p.is_invalid(), "malformed knob must be invalid: {v}");
        assert!(!p.invalid_reason().unwrap().is_empty());
    }
    // A zero initial delay stays legal and the defaults are untouched.
    let p = ProbeSpec::from_json(&json!({"httpGet": {}, "initialDelaySeconds": 0}));
    assert!(!p.is_invalid());
    assert_eq!(p.initial_delay_seconds, 0);
    assert_eq!(
        (
            p.period_seconds,
            p.timeout_seconds,
            p.failure_threshold,
            p.success_threshold
        ),
        (10, 1, 3, 1)
    );
}

/// Second-round review: `terminationGracePeriodSeconds` is a legal
/// upstream Probe field the prober recognizes but does not need (an exec
/// probe is bounded by `timeoutSeconds`). It must neither turn the probe
/// `Invalid` nor be reported as an unknown handler; a malformed value
/// (negative, fractional, non-numeric) is a malformed declaration.
/// Third-round review: `0` is INVALID too -- the prober never exercises a
/// zero kill-grace (no probe process is killed/drained), so the value is
/// surfaced instead of being silently ignored; every `>= 1` stays legal.
#[test]
fn parse_accepts_termination_grace_period_seconds_as_an_ignored_knob() {
    let p = ProbeSpec::from_json(&json!({
        "httpGet": {"path": "/z"},
        "terminationGracePeriodSeconds": 30
    }));
    assert!(!p.is_invalid(), "recognized knob, not a malformed probe");
    assert_eq!(
        p.handler,
        ProbeHandler::HttpGet(HttpGetSpec {
            path: "/z".into(),
            port: 80
        })
    );
    // Explicit null (default) and every positive value are legal.
    for v in [
        json!({"tcpSocket": {"port": 1}, "terminationGracePeriodSeconds": null}),
        json!({"tcpSocket": {"port": 1}, "terminationGracePeriodSeconds": 1}),
        json!({"tcpSocket": {"port": 1}, "terminationGracePeriodSeconds": 300}),
    ] {
        assert!(!ProbeSpec::from_json(&v).is_invalid(), "{v}");
    }
    // `0` and malformed values are Invalid with the knob named in the
    // reason; the zero case must not read as a legal default.
    for v in [
        json!({"httpGet": {}, "terminationGracePeriodSeconds": 0}),
        json!({"httpGet": {}, "terminationGracePeriodSeconds": -1}),
        json!({"httpGet": {}, "terminationGracePeriodSeconds": 1.5}),
        json!({"httpGet": {}, "terminationGracePeriodSeconds": "slow"}),
        json!({"httpGet": {}, "terminationGracePeriodSeconds": true}),
    ] {
        let p = ProbeSpec::from_json(&v);
        assert!(
            p.is_invalid(),
            "malformed ignored knob must be invalid: {v}"
        );
        let reason = p.invalid_reason().unwrap();
        assert!(reason.contains("terminationGracePeriodSeconds"), "{reason}");
        assert!(reason.contains("positive integer (>= 1)"), "{reason}");
    }
    // Alone it is still "no handler declared" -- never an "unsupported
    // handler" -- so the operator-facing event names the real problem.
    let p = ProbeSpec::from_json(&json!({"terminationGracePeriodSeconds": 30}));
    assert!(p.is_invalid());
    let reason = p.invalid_reason().unwrap();
    assert!(reason.contains("no probe handler declared"), "{reason}");
    assert!(
        !reason.contains("terminationGracePeriodSeconds"),
        "{reason}"
    );
}

/// Second-round review: a non-empty `tcpSocket.host` is Invalid exactly
/// like `httpGet.host` -- the prober dials the pod IP, so honoring the
/// field silently would probe something other than what the spec says.
#[test]
fn parse_rejects_non_empty_tcp_socket_host() {
    for v in [
        json!({"tcpSocket": {"port": 8080, "host": "example.com"}}),
        json!({"tcpSocket": {"port": 8080, "host": "127.0.0.1"}}),
        json!({"tcpSocket": {"port": 8080, "host": 7}}),
    ] {
        let p = ProbeSpec::from_json(&v);
        assert!(p.is_invalid(), "tcpSocket.host must be invalid: {v}");
        let reason = p.invalid_reason().unwrap();
        assert!(reason.contains("tcpSocket.host"), "{reason}");
        assert!(reason.contains("pod IP"), "{reason}");
    }
    // Absent, null and the empty string keep the pod-IP default.
    for v in [
        json!({"tcpSocket": {"port": 8080}}),
        json!({"tcpSocket": {"port": 8080, "host": null}}),
        json!({"tcpSocket": {"port": 8080, "host": ""}}),
    ] {
        assert_eq!(
            ProbeSpec::from_json(&v).handler,
            ProbeHandler::TcpSocket(TcpSocketSpec { port: 8080 }),
            "{v}"
        );
    }
}

#[test]
fn parse_tcp_socket_numeric_port() {
    let p = ProbeSpec::from_json(&json!({"tcpSocket": {"port": 8080}}));
    assert_eq!(
        p.handler,
        ProbeHandler::TcpSocket(TcpSocketSpec { port: 8080 })
    );
    assert_eq!(
        (p.period_seconds, p.timeout_seconds, p.failure_threshold),
        (10, 1, 3),
        "upstream defaults apply to every handler kind (T4.8)"
    );
    // Overrides still apply.
    let p = ProbeSpec::from_json(
        &json!({"tcpSocket": {"port": 9999}, "periodSeconds": 2, "failureThreshold": 2}),
    );
    assert_eq!(
        p.handler,
        ProbeHandler::TcpSocket(TcpSocketSpec { port: 9999 })
    );
    assert_eq!((p.period_seconds, p.failure_threshold), (2, 2));
}

#[test]
fn parse_exec_command_verbatim() {
    let p = ProbeSpec::from_json(&json!({"exec": {"command": ["/bin/wfstep", "probe-ok"]}}));
    assert_eq!(
        p.handler,
        ProbeHandler::Exec(ExecSpec {
            command: vec!["/bin/wfstep".to_string(), "probe-ok".to_string()]
        })
    );
    // argv is taken verbatim: shell metacharacters stay data words.
    let p = ProbeSpec::from_json(&json!({"exec": {"command": ["a b", "|rm -rf"]}}));
    match p.handler {
        ProbeHandler::Exec(ExecSpec { command }) => {
            assert_eq!(command, vec!["a b".to_string(), "|rm -rf".to_string()])
        }
        other => panic!("expected exec handler, got {other:?}"),
    }
}

/// G62: every malformed/unsupported declaration parses to a DECLARED
/// probe with an `Invalid` handler and a reason — never to `None`, which
/// used to read as "undeclared" and fail the container open to Ready.
#[test]
fn parse_marks_malformed_handlers_invalid() {
    for v in [
        json!({}),
        json!({"httpGet": null}),
        json!({"grpc": {"port": 1}}),
        json!(42),
        json!({"httpGet": {"path": "/z", "port": "http"}}),
        json!({"httpGet": {"path": "/z", "port": 0}}),
        json!({"httpGet": {"path": "/z", "port": 70000}}),
        json!({"httpGet": {"path": "/z", "scheme": "HTTPS"}}),
        json!({"httpGet": {"path": "/z", "host": "example.com"}}),
        json!({"httpGet": {"path": "/z", "httpHeaders": [{"name": "X", "value": "y"}]}}),
        // Named (string) tcp port: IntOrString is unsupported -> invalid.
        json!({"tcpSocket": {"port": "http"}}),
        json!({"tcpSocket": {}}),
        json!({"tcpSocket": {"port": 0}}),
        // exec needs a non-empty array of plain strings.
        json!({"exec": {}}),
        json!({"exec": {"command": []}}),
        json!({"exec": {"command": [42]}}),
        json!({"exec": {"command": "not-an-array"}}),
    ] {
        let p = ProbeSpec::from_json(&v);
        assert!(p.is_invalid(), "malformed handler -> invalid: {v}");
        assert!(
            !p.invalid_reason().unwrap().is_empty(),
            "reason required: {v}"
        );
    }
}

/// A NAMED httpGet port must never silently fall back to 80 (G62): it is
/// invalid, so the container stays NotReady instead of probing :80.
#[test]
fn named_http_port_is_invalid_not_port_80() {
    let p = ProbeSpec::from_json(&json!({"httpGet": {"path": "/z", "port": "http"}}));
    assert!(p.is_invalid());
    assert_ne!(
        p.handler,
        ProbeHandler::HttpGet(HttpGetSpec {
            path: "/z".into(),
            port: 80
        })
    );
    assert!(p.invalid_reason().unwrap().contains("named port"));
}

/// G62: several handlers at once is a malformed declaration — upstream
/// validates exactly one, so there is no "first match wins" precedence.
#[test]
fn parse_rejects_overlapping_handlers() {
    let p = ProbeSpec::from_json(
        &json!({"httpGet": {"port": 1}, "tcpSocket": {"port": 2}, "exec": {"command": ["x"]}}),
    );
    assert!(p.is_invalid());
    assert!(p.invalid_reason().unwrap().contains("exactly one"));
}
