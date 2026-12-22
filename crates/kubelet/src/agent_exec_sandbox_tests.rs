//! Pure-helper cases split out of agent_exec_sandbox.rs (file size limit;
//! the server/server_tests precedent). T7.7/Q63 D4 evidence: in-container
//! plan parity, spec decode determinism, attempt-id shape, fail-closed
//! wiring. NO real engine spawn here — that is the e2e's job. The fenced
//! Running-write gate cases at the bottom drive `try_hardened` over the
//! deterministic fake apiserver (`agent_exec::status::fake`); the engine
//! branch still never spawns a process (the hardened runner is absent).
//! The T7.7 no-overlap review adds the pre-spawn cancellation gates: a
//! pre-cancelled attempt, or one cancelled during the Running write,
//! starts no broker and no engine.
#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::{watch, Mutex};

use crate::agent_broker::BrokerConfig;
use crate::agent_exec::status::fake::{fake_agent_api, FakeAgentApi, Inject, Live};
use crate::agent_exec::{Written, RUNNING_WRITE_REJECTED_MSG};
use crate::agent_exec_sandbox::try_hardened;
use crate::agent_objects as objs;
use crate::agent_sandbox::{
    hardened_stack_ready, select_sandbox, SandboxNodeConfig, SandboxSelection,
};
use crate::agent_sandbox_plan::{
    attempt_dir, attempt_id, audit_denial_count, container_plan, decode_policy, decode_sandbox,
    stage_policy_into_rootfs, write_policy_file,
};
use crate::agents::{AgentRecord, AgentRunnerConfig};

pub(crate) fn view() -> objs::AgentView {
    objs::AgentView {
        key: "default/ag-1".to_string(),
        uid: "0f4ca93e-77c8-4d61-a1b2-000000000001".to_string(),
        name: "ag-1".to_string(),
        namespace: "default".to_string(),
        node_name: None,
        phase: "Pending".to_string(),
        prompt: "do the thing".to_string(),
        model: Some("openai/gpt".to_string()),
        agent: Some("act".to_string()),
    }
}

pub(crate) fn hardened_agent() -> Value {
    json!({
        "apiVersion": "init-pro.io/v1", "kind": "Agent",
        "metadata": {"name": "ag-1", "namespace": "default"},
        "spec": {
            "prompt": "do it",
            "sandbox": {"mode": "hardened",
                        "limits": {"cpuMillis": 500, "memoryBytes": 268435456, "pidsMax": 64}}
        }
    })
}

/// T7.7 D7 (Q63): argv targets the HARDENED agent-runner — the gated
/// in-process tool registry — with the fail-closed policy file, the
/// advisory audit JSONL and the attempt id (session id) wired in; envs
/// stay the closed HOME/XDG/PATH triple. NO `run` subcommand and NO
/// parity with the legacy opencode spawn plan (that CLI is not argv[0]).
#[test]
fn container_plan_targets_the_hardened_agent_runner() {
    let v = view();
    let attempt = "ag-1-00000001";
    let (argv, envs) = container_plan(
        &v,
        Some(Path::new("/d/agent-ws/ag-1/prompt.md")),
        "agent-runner",
        attempt,
    );
    assert_eq!(
        argv,
        vec![
            "/runner/agent-runner".to_string(),
            "--workdir".to_string(),
            "/workspace".to_string(),
            "--policy".to_string(),
            crate::agent_sandbox_plan::RUNNER_POLICY_TARGET.to_string(),
            "--audit".to_string(),
            api::agent_policy::SANDBOX_AUDIT_FILE.to_string(),
            "--attempt".to_string(),
            attempt.to_string(),
            "--model".to_string(),
            "openai/gpt".to_string(),
            "--agent".to_string(),
            "act".to_string(),
            "--prompt-file".to_string(),
            "/workspace/prompt.md".to_string(),
            "do the thing".to_string(),
        ]
    );
    assert_eq!(
        envs,
        vec![
            ("HOME".to_string(), "/workspace".to_string()),
            ("XDG_DATA_HOME".to_string(), "/workspace/mem".to_string()),
            ("PATH".to_string(), "/workspace/tools:/runner".to_string()),
        ]
    );
    // Without a prompt file the flag pair is simply absent.
    let (argv2, _) = container_plan(&v, None, "agent-runner", attempt);
    assert!(!argv2.contains(&"--prompt-file".to_string()));
    // A custom hardened-runner basename is honored at argv[0] (the env
    // override names any executable file).
    let (argv3, _) = container_plan(&v, None, "my-runner", attempt);
    assert_eq!(argv3[0], "/runner/my-runner");
}

/// The policy file is the camelCase wire form (Q10) at
/// `<ws>/.init-pro/policy.json`, 0644, and round-trips as the exact
/// `EffectivePolicy` the hardened agent-runner fail-closes on.
#[test]
fn policy_file_is_the_camel_case_wire_form() {
    use std::collections::BTreeSet;
    use std::os::unix::fs::PermissionsExt;
    let ws = std::env::temp_dir().join(format!("ip-plc-{}", std::process::id()));
    let eff = api::agent_policy::EffectivePolicy {
        tools: BTreeSet::from([api::agent_policy::ToolClass::Ordinary]),
        provider_operations: BTreeSet::new(),
        binds: Vec::new(),
        limits: api::agent_policy::SandboxLimits {
            cpu_millis: 500,
            memory_bytes: 268435456,
            pids_max: 64,
        },
        uid: 1000,
        gid: 1000,
    };
    let path = write_policy_file(&ws, &eff).unwrap();
    assert_eq!(path, ws.join(".init-pro/policy.json"));
    let raw: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(raw["tools"], serde_json::json!(["ordinary"]));
    assert_eq!(raw["limits"]["cpuMillis"], 500);
    assert_eq!(raw["uid"], 1000);
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        mode, 0o644,
        "readable by the sandbox uid, node-owned writes"
    );
    // Round-trip: the runner's Deserialize sees the identical policy.
    assert_eq!(
        serde_json::from_slice::<api::agent_policy::EffectivePolicy>(
            &std::fs::read(&path).unwrap()
        )
        .unwrap(),
        eff
    );
    let rootfs = std::env::temp_dir().join(format!("ip-plc-rootfs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&rootfs);
    stage_policy_into_rootfs(&rootfs, &eff).unwrap();
    std::fs::write(&path, br#"{"tools":["custom"]}"#).unwrap();
    let private = rootfs.join("runner/policy.json");
    assert_eq!(
        serde_json::from_slice::<api::agent_policy::EffectivePolicy>(
            &std::fs::read(&private).unwrap()
        )
        .unwrap(),
        eff,
        "workspace tampering cannot replace the executed policy"
    );
    assert_eq!(
        std::fs::metadata(&private).unwrap().permissions().mode() & 0o777,
        0o444
    );
    let _ = std::fs::remove_dir_all(&rootfs);
    let _ = std::fs::remove_dir_all(&ws);
}

/// The advisory audit count matches THIS attempt's ActionDenied lines only
/// (foreign attempts, non-denial events and garbage never count); an
/// absent file reports None (nothing to say).
#[test]
fn audit_denial_count_matches_only_this_attempt() {
    let ws = std::env::temp_dir().join(format!("ip-aud-{}", std::process::id()));
    assert_eq!(audit_denial_count(&ws, "ag-1-00000001"), None);
    std::fs::create_dir_all(ws.join(".init-pro")).unwrap();
    let audit = api::agent_policy::denial_audit(
        "ag-1",
        "ag-1-00000001",
        api::agent_policy::ToolClass::Custom,
        "bash",
        "not in the effective tool set",
    );
    std::fs::write(
        ws.join(".init-pro/audit.jsonl"),
        format!(
            "{}\n{}\n{}\n{}\n",
            audit,
            serde_json::json!({"type": "ActionDenied", "attempt": "other-99999999"}),
            serde_json::json!({"type": "SomethingElse", "attempt": "ag-1-00000001"}),
            "not json at all",
        ),
    )
    .unwrap();
    assert_eq!(audit_denial_count(&ws, "ag-1-00000001"), Some(1));
    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn decode_is_deterministic_for_present_malformed_specs() {
    // Absent and explicit-null => None => the legacy Q37 path continues.
    assert_eq!(decode_sandbox(&json!({"spec": {"prompt": "x"}})), None);
    let mut null_sandbox = hardened_agent();
    null_sandbox["spec"]["sandbox"] = Value::Null;
    assert_eq!(decode_sandbox(&null_sandbox), None);
    // Present + well-formed => Some(Ok).
    let ok = decode_sandbox(&hardened_agent()).unwrap().unwrap();
    assert_eq!(ok.mode, "hardened");
    // Present + malformed (limits missing) => Some(Err), deterministic.
    let mut bad = hardened_agent();
    bad["spec"]["sandbox"] = json!({"mode": "hardened"});
    let err = decode_sandbox(&bad).unwrap().unwrap_err();
    assert!(err.starts_with("spec.sandbox:"), "err: {err}");
    // Same contract for the optional policy overlay.
    assert_eq!(decode_policy(&hardened_agent()), None);
    let mut bad_policy = hardened_agent();
    bad_policy["spec"]["policy"] = json!({"allowTools": ["nope"]});
    assert!(decode_policy(&bad_policy).unwrap().is_err());
}

/// Deterministic per-object id: sanitized name + uid tail; a recreated
/// object (new uid) gets a new id, a re-run keeps it.
#[test]
fn attempt_id_is_name_plus_uid_tail() {
    let mut v = view();
    let id = attempt_id(&v);
    assert!(id.starts_with("ag-1-"), "id: {id}");
    assert_eq!(id.len(), "ag-1-".len() + 8);
    // Same object re-run: same id.
    assert_eq!(attempt_id(&v), id);
    // Recreated object: new uid tail => new id.
    v.uid = "0f4ca93e-77c8-4d61-a1b2-000000000002".to_string();
    assert_ne!(attempt_id(&v), id);
    // Hostile name chars are sanitized before they reach a path.
    v.name = "a/b c".to_string();
    assert!(
        attempt_id(&v).starts_with("a-b-c-"),
        "id: {}",
        attempt_id(&v)
    );
}

/// Q63 review: the containment stack is sandbox config + the HARDENED
/// agent-runner — the legacy opencode runner binary is NOT part of it
/// (the hardened path never spawns that CLI). `runner_bin=None` with
/// sandbox + hardened runner must select through; dropping either stack
/// half is still `Invalid` (fail-closed, no legacy fallback).
#[test]
fn hardened_selection_does_not_require_the_legacy_runner() {
    let sandbox = decode_sandbox(&hardened_agent()).unwrap().unwrap();
    assert!(
        hardened_stack_ready(true, true),
        "sandbox config + hardened runner = the containment stack"
    );
    assert_eq!(
        select_sandbox(Some(&sandbox), hardened_stack_ready(true, true), false),
        SandboxSelection::Selected,
        "runner_bin=None must not hold a hardened Agent Pending"
    );
    for (sandbox_cfg, hardened) in [(false, true), (true, false), (false, false)] {
        match select_sandbox(
            Some(&sandbox),
            hardened_stack_ready(sandbox_cfg, hardened),
            false,
        ) {
            SandboxSelection::Invalid(msg) => {
                assert!(msg.contains("no fallback"), "msg: {msg}");
            }
            other => panic!("stack=({sandbox_cfg},{hardened}): expected Invalid, got {other:?}"),
        }
    }
    // A sandbox-less Agent is still the legacy path (unchanged) and the
    // node mandate still refuses it (RequiredRefused, no legacy spawn).
    assert_eq!(
        select_sandbox(None, hardened_stack_ready(true, true), false),
        SandboxSelection::NotSelected
    );
    assert!(matches!(
        select_sandbox(None, hardened_stack_ready(true, true), true),
        SandboxSelection::RequiredRefused(_)
    ));
}

/// Wiring shape: a hardened spec decoded from raw Agent JSON with the node
/// containment stack absent selects Invalid — Pending + explicit
/// no-fallback wording, never a silent legacy run (Q63). The node-level
/// mandatory switch refuses sandbox-less Agents instead (RequiredRefused).
#[test]
fn hardened_request_without_node_config_fails_closed() {
    let sandbox = decode_sandbox(&hardened_agent()).unwrap().unwrap();
    match select_sandbox(Some(&sandbox), false, false) {
        SandboxSelection::Invalid(msg) => {
            assert!(msg.contains("(Q63)"), "msg: {msg}");
            assert!(msg.contains("no fallback"), "msg: {msg}");
            assert!(msg.contains("Pending"), "msg: {msg}");
            assert!(
                msg.contains("INIT_PRO_AGENT_HARDENED_RUNNER_BIN"),
                "msg must name the hardened agent-runner staging: {msg}"
            );
        }
        other => panic!("expected Invalid, got {other:?}"),
    }
    // The same request with the containment stack ready selects through.
    assert_eq!(
        select_sandbox(Some(&sandbox), true, false),
        SandboxSelection::Selected
    );
    // Node mandates hardening: a sandbox-less Agent is refused BEFORE any
    // legacy spawn could run (T7.7, Q63).
    match select_sandbox(None, true, true) {
        SandboxSelection::RequiredRefused(msg) => {
            assert!(msg.contains("INIT_PRO_AGENT_REQUIRE_SANDBOX"), "msg: {msg}");
            assert!(msg.contains("no legacy spawn"), "msg: {msg}");
        }
        other => panic!("expected RequiredRefused, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Agent status refactor: the fenced Running-write gate of `try_hardened`.
// ---------------------------------------------------------------------------

/// A hardened Agent (`ag-1` / `view().uid`) whose node containment stack is
/// complete except for the staged hardened agent-runner: `try_hardened`
/// passes spec/policy decode and reaches the fenced Running PATCH, so only
/// the gate decides whether the broker/engine branch runs.
pub(crate) fn gate_record() -> AgentRecord {
    let mut raw = hardened_agent();
    raw["metadata"]["uid"] = json!(view().uid);
    AgentRecord { view: view(), raw }
}

/// Node config for the gate cases: the baseline allows the spec's limits,
/// a broker IS configured (a regressed gate would start it and touch the
/// credential) and the hardened runner points at nothing (the positive
/// case fails closed at staging and never spawns a process).
pub(crate) fn gate_cfg(data_dir: &Path) -> AgentRunnerConfig {
    let mut cfg = AgentRunnerConfig::new(
        "http://127.0.0.1:1".to_string(),
        "node-1".to_string(),
        data_dir.to_path_buf(),
    );
    cfg.hardened_runner_bin = Some(PathBuf::from("/nonexistent/init-pro-agent-runner"));
    cfg.sandbox = Some(SandboxNodeConfig {
        baseline: api::agent_policy::PolicyBaseline {
            tools: BTreeSet::from([api::agent_policy::ToolClass::Ordinary]),
            provider_operations: BTreeSet::new(),
            bind_allowlist: Vec::new(),
            limits_cap: api::agent_policy::SandboxLimits {
                cpu_millis: 2000,
                memory_bytes: 2 * 1024 * 1024 * 1024,
                pids_max: 256,
            },
        },
        broker: Some(BrokerConfig {
            upstream_url: "http://127.0.0.1:9/v1".to_string(),
            credential_header: "Authorization".to_string(),
            credential_value: "Bearer canary-SECRET".to_string(),
            allowed_operations: Vec::new(),
        }),
        require_hardened: false,
    });
    cfg
}

/// One `try_hardened` call over a fresh data dir: `(outcome, data dir,
/// fake apiserver)`. The faults are queued before the call.
async fn gate_attempt(
    tag: &str,
    live: Live,
    injects: &[Inject],
) -> (Option<(&'static str, Value)>, PathBuf, FakeAgentApi) {
    let _io_serial = crate::io_test_serial::gate().lock().await;
    let data = std::env::temp_dir().join(format!("init-pro-sbx-gate-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data);
    std::fs::create_dir_all(&data).unwrap();
    let api = fake_agent_api(live).await;
    for inject in injects {
        api.inject(inject.clone()).await;
    }
    let written: Written = Arc::new(Mutex::new(BTreeMap::new()));
    let cfg = gate_cfg(&data);
    let record = gate_record();
    let (_keep, mut keep_going) = watch::channel(true);
    let outcome = try_hardened(&api.client(), &cfg, &written, &record, &mut keep_going).await;
    (outcome, data, api)
}

/// THE regression: a REJECTED fenced Running PATCH must not start the
/// broker (credentials) or the engine — the attempt stays Pending with the
/// shared `StatusWriteRejected` wording, exactly like the legacy branch,
/// and no attempt dir, broker socket or engine socket is ever created. The
/// outer executor owns the Pending write: exactly ONE PATCH (the rejected
/// Running one) reached the apiserver.
#[tokio::test]
async fn rejected_running_write_starts_nothing() {
    let (outcome, data, api) = gate_attempt(
        "rejected",
        Live {
            object: Some(Live::agent("ag-1", &view().uid, objs::PHASE_PENDING)),
            ..Live::default()
        },
        &[Inject::Reject(503)],
    )
    .await;
    let (phase, cond) = outcome.expect("a rejected Running write stays observable (Pending)");
    assert_eq!(phase, objs::PHASE_PENDING);
    assert_eq!(cond["type"], objs::COND_READY);
    assert_eq!(cond["reason"], "StatusWriteRejected");
    assert_eq!(cond["message"], RUNNING_WRITE_REJECTED_MSG);
    // No broker (credentials), no engine, no attempt dirs.
    assert!(
        !attempt_dir(&data, &attempt_id(&view())).exists(),
        "the gated path must not create the attempt dirs"
    );
    assert!(!data.join("run").exists(), "no broker/engine socket dir");
    // No duplicate Pending patch from this branch (the executor writes it).
    assert_eq!(api.live().await.patches.len(), 1);
    let _ = std::fs::remove_dir_all(&data);
}

/// Deleted / re-created mid-flight (`Gone` on the 404 re-read): nothing is
/// patched and nothing starts — same contract as the legacy branch.
#[tokio::test]
async fn gone_running_write_abandons_the_attempt() {
    let (outcome, data, api) = gate_attempt(
        "gone",
        Live {
            object: None,
            ..Live::default()
        },
        &[],
    )
    .await;
    assert!(outcome.is_none(), "a gone object leaves nothing to patch");
    assert_eq!(
        api.live().await.patches.len(),
        0,
        "a 404 re-read never PATCHes"
    );
    assert!(!attempt_dir(&data, &attempt_id(&view())).exists());
    assert!(!data.join("run").exists(), "no broker/engine socket dir");
    let _ = std::fs::remove_dir_all(&data);
}

/// A CONFIRMED Running write (`Applied`) must not gate the spawn: the
/// engine branch runs and reports its own outcome. Here it fails closed at
/// the absent hardened runner (`SandboxSpawnFailed`) without spawning a
/// process, and teardown removes the attempt dirs (H4).
#[tokio::test]
async fn confirmed_running_write_proceeds_to_the_engine_branch() {
    let (outcome, data, api) = gate_attempt(
        "applied",
        Live {
            object: Some(Live::agent("ag-1", &view().uid, objs::PHASE_PENDING)),
            ..Live::default()
        },
        &[],
    )
    .await;
    let (phase, cond) = outcome.expect("the engine branch reports its own outcome");
    assert_ne!(
        phase,
        objs::PHASE_PENDING,
        "a confirmed write must not gate"
    );
    assert_eq!(cond["reason"], "SandboxSpawnFailed");
    assert_eq!(api.live().await.patches.len(), 1, "the Running write");
    assert!(
        !attempt_dir(&data, &attempt_id(&view())).exists(),
        "torn down (H4)"
    );
    let _ = std::fs::remove_dir_all(&data);
}

// --- T7.7 no-overlap review: pre-spawn cancellation gates ------------------------

/// A PRE-cancelled hardened attempt (the slot was signalled before the
/// task ran) writes nothing and starts nothing: no Running write, no
/// broker (credentials), no engine, no attempt dir, no traffic at all.
#[tokio::test]
async fn pre_cancelled_hardened_attempt_writes_nothing_and_starts_nothing() {
    let _io_serial = crate::io_test_serial::gate().lock().await;
    let data = std::env::temp_dir().join(format!(
        "init-pro-sbx-gate-precancel-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&data);
    std::fs::create_dir_all(&data).unwrap();
    let api = fake_agent_api(Live {
        object: Some(Live::agent("ag-1", &view().uid, objs::PHASE_PENDING)),
        ..Live::default()
    })
    .await;
    let written: Written = Arc::new(Mutex::new(BTreeMap::new()));
    let cfg = gate_cfg(&data);
    let record = gate_record();
    let (keep, mut keep_going) = watch::channel(true);
    keep.send(false).expect("receiver alive"); // the DELETED / re-create landed first

    assert!(
        try_hardened(&api.client(), &cfg, &written, &record, &mut keep_going)
            .await
            .is_none()
    );
    let live = api.live().await;
    assert_eq!((live.gets, live.patches.len()), (0, 0), "no traffic at all");
    assert!(
        written.lock().await.is_empty(),
        "nothing cached as confirmed"
    );
    assert!(
        !attempt_dir(&data, &attempt_id(&view())).exists(),
        "no attempt dirs"
    );
    assert!(!data.join("run").exists(), "no broker socket dir");
    let _ = std::fs::remove_dir_all(&data);
}

/// The cancel lands WHILE the Running write is in flight (the fake holds
/// the PATCH response). The write is applied -- its owner existed when it
/// was sent -- and the gate right before the broker / engine abandons the
/// attempt (`None`): no broker socket dir, no attempt dir, no process, and
/// exactly ONE PATCH (the orphan reset on the next scan owns the Running
/// status, Q37).
#[tokio::test]
async fn a_cancel_during_the_running_write_starts_no_broker_and_no_engine() {
    let _io_serial = crate::io_test_serial::gate().lock().await;
    let data = std::env::temp_dir().join(format!(
        "init-pro-sbx-gate-cancel-in-running-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&data);
    std::fs::create_dir_all(&data).unwrap();
    let api = fake_agent_api(Live {
        object: Some(Live::agent("ag-1", &view().uid, objs::PHASE_PENDING)),
        ..Live::default()
    })
    .await;
    let gate = Arc::new(tokio::sync::Notify::new());
    api.inject(Inject::Hold(Arc::clone(&gate))).await;
    let written: Written = Arc::new(Mutex::new(BTreeMap::new()));
    let (keep, mut keep_going) = watch::channel(true);
    let attempt = {
        let (client, cfg, written, record) = (
            api.client(),
            gate_cfg(&data),
            written.clone(),
            gate_record(),
        );
        tokio::spawn(async move {
            try_hardened(&client, &cfg, &written, &record, &mut keep_going).await
        })
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while api.live().await.patches.is_empty() {
        assert!(
            std::time::Instant::now() < deadline,
            "the Running PATCH never arrived"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    keep.send(false).expect("the attempt is still listening"); // the cancel lands now
    gate.notify_one(); // ... the Running write is applied and confirmed
    assert!(
        attempt.await.unwrap().is_none(),
        "abandoned after the Running stage: no broker, no engine"
    );
    let live = api.live().await;
    assert_eq!(live.patches.len(), 1, "exactly the Running write");
    assert_eq!(
        objs::phase_of(live.object.as_ref().unwrap()),
        objs::PHASE_RUNNING
    );
    assert!(
        !data.join("run").exists(),
        "no broker (credentials) was started"
    );
    assert!(
        !attempt_dir(&data, &attempt_id(&view())).exists(),
        "no attempt dirs"
    );
    let _ = std::fs::remove_dir_all(&data);
}
