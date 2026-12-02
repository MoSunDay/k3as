//! T7.7 D8 (Q63) fail-closed evidence for the REAL `agent-runner` binary
//! (`env!("CARGO_BIN_EXE_agent-runner")`) in NORMAL mode: when the sandbox
//! env names no per-attempt broker (`INIT_PRO_AGENT_BROKER` unset/blank)
//! the hardened runner must exit 7 with a secret-free reason BEFORE it
//! reads the workspace config, looks up a credential or opens a provider
//! connection — even though a direct path WOULD be available (a valid
//! `api_key` + `base_url` in the workspace config, a matching
//! `OPENAI_API_KEY` in the env and a reachable loopback provider). The Q37
//! legacy direct path is the separate opencoder CLI, never this binary.
//! Probe mode (no LLM) stays broker-independent.

#![forbid(unsafe_code)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

/// The real hardened runner binary (Cargo sets this for integration tests).
const RUNNER: &str = env!("CARGO_BIN_EXE_agent-runner");
/// A FAKE key (never a real credential): the direct path would have sent
/// it upstream, so it is the leak tripwire of this file.
const FAKE_KEY: &str = "sk-fake-runner-fail-closed-key";
const BROKER_ENV: &str = "INIT_PRO_AGENT_BROKER";
/// The actionable marker of the fail-closed reason (naming the env var).
const FAIL_CLOSED_MARK: &str = "INIT_PRO_AGENT_BROKER";

/// Bind a loopback TCP listener and count accepted connections in the
/// background (non-blocking accept + 10 ms poll) until `stop` is set.
/// Returns `(port, hits, stop, worker)`; the reply never matters — only
/// the count does.
fn spawn_counting_provider() -> (
    u16,
    Arc<AtomicUsize>,
    Arc<AtomicBool>,
    thread::JoinHandle<()>,
) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind loopback provider");
    listener.set_nonblocking(true).expect("nonblocking");
    let port = listener.local_addr().expect("local addr").port();
    let hits = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let (h, s) = (hits.clone(), stop.clone());
    let worker = thread::spawn(move || {
        while !s.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut conn, _)) => {
                    h.fetch_add(1, Ordering::SeqCst);
                    let mut buf = [0u8; 4096];
                    let _ = conn.set_read_timeout(Some(Duration::from_millis(200)));
                    let _ = conn.read(&mut buf);
                    let _ = conn.write_all(b"HTTP/1.1 500 counted\r\nContent-Length: 0\r\n\r\n");
                }
                Err(_) => thread::sleep(Duration::from_millis(10)),
            }
        }
    });
    (port, hits, stop, worker)
}

/// Stop the counter, join it and return the number of connections seen.
fn stop_counting(
    hits: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    worker: thread::JoinHandle<()>,
) -> usize {
    stop.store(true, Ordering::SeqCst);
    worker.join().expect("provider worker");
    hits.load(Ordering::SeqCst)
}

/// One isolated workspace (own HOME/XDG dirs so no host config leaks in).
fn workspace(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "init-pro-runner-fail-closed-{tag}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("home")).expect("mkdir home");
    std::fs::create_dir_all(dir.join("xdg")).expect("mkdir xdg");
    dir
}

/// The effective policy the node would have written: ordinary tools + the
/// chat op ALLOWED, so a failure can only come from the missing broker.
fn write_policy(ws: &Path) -> PathBuf {
    let dir = ws.join(".init-pro");
    std::fs::create_dir_all(&dir).expect("mkdir .init-pro");
    let path = dir.join("policy.json");
    std::fs::write(
        &path,
        r#"{"tools":["ordinary"],"providerOperations":["chat/completions"],"binds":[],"limits":{"cpuMillis":1000,"memoryBytes":1073741824,"pidsMax":128},"uid":1000,"gid":1000}"#,
    )
    .expect("write policy.json");
    path
}

/// `<ws>/opencoder.json`: a COMPLETE direct-provider config — the legacy
/// `ChatClient` would have had everything it needs (Q63: must never be used).
fn write_direct_config(ws: &Path, port: u16) {
    std::fs::write(
        ws.join("opencoder.json"),
        format!(
            "{{\"model\":\"fake-direct/fake-model\",\"providers\":{{\"fake-direct\":{{\
             \"base_url\":\"http://127.0.0.1:{port}/v1\",\"api_key\":\"{FAKE_KEY}\"}}}}}}"
        ),
    )
    .expect("write opencoder.json");
}

/// Base argv/env of one runner invocation: isolated HOME/XDG, the fake
/// credential in the env (a second direct route the runner must not take).
fn runner_cmd(ws: &Path, policy: &Path) -> Command {
    let mut cmd = Command::new(RUNNER);
    cmd.arg("--workdir")
        .arg(ws)
        .arg("--policy")
        .arg(policy)
        .arg("--audit")
        .arg(ws.join(".init-pro/audit.jsonl"))
        .env("HOME", ws.join("home"))
        .env("XDG_CONFIG_HOME", ws.join("xdg"))
        .env("XDG_DATA_HOME", ws.join("xdg"))
        .env("OPENAI_API_KEY", FAKE_KEY)
        .current_dir(ws);
    cmd
}

/// Run the REAL runner in NORMAL mode with the given `INIT_PRO_AGENT_BROKER`
/// value (`None` = unset) and the fake direct credential in the env.
fn run_normal(ws: &Path, policy: &Path, broker_env: Option<&str>) -> Output {
    let mut cmd = runner_cmd(ws, policy);
    cmd.arg("--attempt")
        .arg("sa9h-attempt")
        .arg("fail-closed probe prompt");
    match broker_env {
        Some(v) => {
            cmd.env(BROKER_ENV, v);
        }
        None => {
            cmd.env_remove(BROKER_ENV);
        }
    }
    cmd.output().expect("spawn the real agent-runner")
}

fn stderr_of(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn normal_mode_without_a_broker_exits_7_before_any_provider_request() {
    let ws = workspace("host");
    let policy = write_policy(&ws);
    let (port, hits, stop, worker) = spawn_counting_provider();
    write_direct_config(&ws, port);

    let out = run_normal(&ws, &policy, None);
    thread::sleep(Duration::from_millis(300)); // a stray connect must still land in the counter
    let seen = stop_counting(hits, stop, worker);

    let stderr = stderr_of(&out);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(7),
        "normal mode must map the missing broker to exit 7 (RunnerFailed); stderr: {stderr}"
    );
    assert!(
        stderr.contains(FAIL_CLOSED_MARK),
        "actionable reason: {stderr}"
    );
    assert!(
        stderr.contains("fail-closed"),
        "reason names the doctrine: {stderr}"
    );
    assert!(
        !stderr.contains(FAKE_KEY) && !stdout.contains(FAKE_KEY),
        "secret-free error: the fake key leaked"
    );
    assert_eq!(
        seen, 0,
        "the direct provider must never be contacted without the broker"
    );
    assert!(
        !ws.join(".init-pro/reply.md").exists(),
        "no session => no reply mirror"
    );
    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn normal_mode_with_a_blank_broker_env_fails_closed() {
    let ws = workspace("blank");
    let policy = write_policy(&ws);
    let (port, hits, stop, worker) = spawn_counting_provider();
    write_direct_config(&ws, port);
    for blank in ["", "   "] {
        let out = run_normal(&ws, &policy, Some(blank));
        let stderr = stderr_of(&out);
        assert_eq!(out.status.code(), Some(7), "{blank:?}: {stderr}");
        assert!(
            stderr.contains(FAIL_CLOSED_MARK) && !stderr.contains(FAKE_KEY),
            "{blank:?}: {stderr}"
        );
    }
    let seen = stop_counting(hits, stop, worker);
    assert_eq!(seen, 0, "a blank broker env must not open a direct path");
    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn probe_mode_needs_no_broker() {
    // The deterministic no-LLM surface is broker-independent by contract.
    let ws = workspace("probe");
    let policy = write_policy(&ws);
    let out = runner_cmd(&ws, &policy)
        .arg("--attempt")
        .arg("sa9h-probe")
        .arg("--probe-list")
        .env_remove(BROKER_ENV)
        .output()
        .expect("spawn the real agent-runner");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "--probe-list without a broker: {stdout}{}",
        stderr_of(&out)
    );
    assert!(
        stdout.lines().any(|l| l == "read"),
        "advertises the ordinary surface: {stdout}"
    );
    let _ = std::fs::remove_dir_all(&ws);
}
