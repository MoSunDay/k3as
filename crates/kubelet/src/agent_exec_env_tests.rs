//! Q63 env-hygiene regression cases for the LEGACY (non-sandbox) Q37 Agent
//! runner (T7.1 Phase B): the node-side broker/operator env must NEVER
//! reach an unsandboxed opencoder/tool subprocess, while the Q35/Q37 user
//! provider env (`OPENAI_API_KEY`, ...) and the normal PATH/HOME stay
//! inherited -- never a full `env_clear`. The hardened (T7.7/Q63) path is a
//! separate, closed env contract and must stay untouched.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use super::*;
use crate::agent_objects as objs;

/// `("K", "V")` rows as `std::env::vars_os`-shaped pairs.
fn pairs(rows: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
    rows.iter()
        .map(|(k, v)| (OsString::from(k), OsString::from(v)))
        .collect()
}

/// A realistic inherited node env: operator/broker internals first, then
/// the user provider + normal process env that must survive.
const INHERITED: &[(&str, &str)] = &[
    // --- node-operator / broker internals (must ALL be stripped) ---------
    ("INIT_PRO_AGENT_BROKER_CREDENTIAL", "secret-canary"),
    ("INIT_PRO_AGENT_BROKER_CREDENTIAL_HEADER", "Authorization"),
    ("INIT_PRO_AGENT_BROKER_UPSTREAM", "http://127.0.0.1:9/v1"),
    ("INIT_PRO_AGENT_BROKER_OPS", "chat, embed"),
    // A future/unknown broker knob still rides the reserved namespace.
    ("INIT_PRO_AGENT_BROKER_TIMEOUT", "5"),
    // The in-container broker socket (meaningless + forbidden on the host).
    ("INIT_PRO_AGENT_BROKER", "/broker/provider.sock"),
    ("INIT_PRO_AGENT_SANDBOX", "1"),
    ("INIT_PRO_AGENT_REQUIRE_SANDBOX", "true"),
    ("INIT_PRO_AGENT_HARDENED_RUNNER_BIN", "/d/bin/agent-runner"),
    ("INIT_PRO_AGENT_RUNNER_BIN", "/d/bin/opencoder"),
    ("INIT_PRO_AGENT_EXEC_TIMEOUT_SECS", "3"),
    ("INIT_PRO_TOKEN", "node-join-secret"),
    // --- Q35/Q37 user provider env + normal process env (must survive) ---
    ("OPENAI_API_KEY", "user-openai-key"),
    ("OPENROUTER_API_KEY", "user-openrouter-key"),
    ("PATH", "/usr/local/bin:/usr/bin:/bin"),
    ("HOME", "/home/node"),
    ("LANG", "C.UTF-8"),
];

/// The Q37 spawn plan env (`HOME`/`XDG_DATA_HOME`/`PATH` workspace mapping).
fn plan() -> objs::SpawnPlan {
    objs::SpawnPlan {
        args: vec!["run".to_string(), "do it".to_string()],
        envs: vec![
            ("HOME".to_string(), "/ws/ag-1".to_string()),
            ("XDG_DATA_HOME".to_string(), "/ws/ag-1/mem".to_string()),
            ("PATH".to_string(), "/ws/ag-1/tools:/usr/bin".to_string()),
        ],
        workdir: PathBuf::from("/ws/ag-1"),
    }
}

#[test]
fn node_operator_env_is_the_reserved_init_pro_namespace() {
    for name in [
        "INIT_PRO_AGENT_BROKER_CREDENTIAL",
        "INIT_PRO_AGENT_BROKER_CREDENTIAL_HEADER",
        "INIT_PRO_AGENT_BROKER_UPSTREAM",
        "INIT_PRO_AGENT_BROKER_OPS",
        "INIT_PRO_AGENT_BROKER",
        "INIT_PRO_AGENT_SANDBOX",
        "INIT_PRO_AGENT_REQUIRE_SANDBOX",
        "INIT_PRO_AGENT_HARDENED_RUNNER_BIN",
        "INIT_PRO_AGENT_RUNNER_BIN",
        "INIT_PRO_AGENT_EXEC_TIMEOUT_SECS",
        "INIT_PRO_TOKEN",
    ] {
        assert!(is_node_operator_env(name), "{name} must be stripped");
    }
    for name in [
        "OPENAI_API_KEY",
        "OPENROUTER_API_KEY",
        "ANTHROPIC_API_KEY",
        "PATH",
        "HOME",
        "LANG",
        "XDG_DATA_HOME",
    ] {
        assert!(
            !is_node_operator_env(name),
            "{name} must stay inherited (Q35/Q37)"
        );
    }
}

#[test]
fn legacy_command_strips_broker_and_operator_env_only() {
    let inherited = pairs(INHERITED);

    // Pure name selection: exactly the INIT_PRO_* subset, order preserved.
    let stripped = node_operator_env_names(pairs(INHERITED));
    let expected: Vec<OsString> = INHERITED
        .iter()
        .filter(|(k, _)| is_node_operator_env(k))
        .map(|(k, _)| OsString::from(k))
        .collect();
    assert_eq!(stripped, expected);
    assert_eq!(stripped.len(), 12, "every operator/broker var is selected");

    // The real command (same fn production uses): explicit removals are
    // exactly those names; provider/normal env is never touched.
    let cmd = legacy_command(Path::new("/d/bin/opencoder"), &plan(), inherited);
    let mut removed = Vec::new();
    let mut set = Vec::new();
    for (k, v) in cmd.as_std().get_envs() {
        match v {
            Some(v) => set.push((k.to_os_string(), v.to_os_string())),
            None => removed.push(k.to_os_string()),
        }
    }
    let mut sorted_removed = removed.clone();
    sorted_removed.sort();
    let mut sorted_expected = expected.clone();
    sorted_expected.sort();
    assert_eq!(sorted_removed, sorted_expected, "operator env removed");

    // Q37 plan env is applied verbatim (workspace HOME/XDG/PATH mapping).
    let mut sorted_set = set.clone();
    sorted_set.sort();
    let mut expected_set = pairs(&[
        ("HOME", "/ws/ag-1"),
        ("XDG_DATA_HOME", "/ws/ag-1/mem"),
        ("PATH", "/ws/ag-1/tools:/usr/bin"),
    ]);
    expected_set.sort();
    assert_eq!(sorted_set, expected_set, "spawn-plan env applied");

    // The operator credential is NOT inherited by the child, and the
    // provider/plan env is neither removed nor re-set (inheritance stays
    // untouched -- no env_clear anywhere).
    assert!(removed.contains(&OsString::from("INIT_PRO_AGENT_BROKER_CREDENTIAL")));
    for name in ["OPENAI_API_KEY", "OPENROUTER_API_KEY", "LANG"] {
        assert!(
            !removed.iter().any(|k| k.as_os_str() == OsStr::new(name)),
            "{name} must not be removed"
        );
        assert!(
            !set.iter().any(|(k, _)| k.as_os_str() == OsStr::new(name)),
            "{name} must stay plain inherited env"
        );
    }
}

#[test]
fn hardened_sandbox_env_contract_is_untouched() {
    // The hardened (T7.7/Q63) path is a DIFFERENT contract: its closed
    // in-container env deliberately carries the per-attempt broker socket.
    // The legacy stripping above must never run on that path.
    let env =
        crate::agent_sandbox::sanitize_env(&plan().envs, Some(Path::new("/broker/provider.sock")));
    assert!(
        env.iter()
            .any(|e| e == "INIT_PRO_AGENT_BROKER=/broker/provider.sock"),
        "hardened env still carries the in-container broker socket: {env:?}"
    );
    assert!(
        env.iter().any(|e| e == "HOME=/ws/ag-1"),
        "hardened env keeps the plan env: {env:?}"
    );
    // The very same name is operator-internal on the host -- which is
    // exactly why the legacy (unsandboxed) command must filter it out.
    assert!(is_node_operator_env("INIT_PRO_AGENT_BROKER"));
}
