//! Pure seam for node-side `Agent` execution (TODO **T7.1** Phase B / B1,
//! decisions **Q35** + **Q37**): view extraction from raw JSON, the
//! subprocess argv/env mapping, status merge-patch payloads, and lifecycle
//! transition decisions. NO I/O -- everything here is unit-testable without
//! a server, a mount, or a runner binary.
//!
//! Two locked conventions shape this module:
//! - **Q35**: credentials never enter the spec. The runner only ever reads
//!   `OPENAI_API_KEY`-style vars from ITS OWN inherited environment; this
//!   module merely decides WHICH paths/dirs the subprocess sees.
//! - **Q37 directory layout** (anyhome export `/agent/<name>`, mounted by
//!   the runner): `prompt.md` (persona override), `skills/`, `tools/`,
//!   `mem/`, optional `AGENTS.md`.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::objects::pod_key as object_key;

/// The workspace contract annotation (SSOT: `common::workspace`; kubelet
/// cannot depend on controllers, so the key is asserted equal in tests).
pub const WORKSPACE_ANNOTATION: &str = "init-pro.io/workspace";

/// Agent `status.phase` values (mirror of `api::agent`; Pod-lifecycle parity).
pub const PHASE_PENDING: &str = "Pending";
pub const PHASE_RUNNING: &str = "Running";
pub const PHASE_SUCCEEDED: &str = "Succeeded";
pub const PHASE_FAILED: &str = "Failed";

/// The runner-owned condition type (the scheduler owns `Scheduled`).
pub const COND_READY: &str = "Ready";

/// The flattened, node-relevant view of one Agent object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentView {
    /// `"namespace/name"`.
    pub key: String,
    /// `metadata.uid`: the object IDENTITY across delete/recreate (F4);
    /// empty when the server omits it (plain-name dedupe fallback).
    pub uid: String,
    pub name: String,
    pub namespace: String,
    /// Node binding (`spec.nodeName`); `None` = not yet scheduled.
    pub node_name: Option<String>,
    /// `status.phase`, defaulting to `Pending` when absent (api parity).
    pub phase: String,
    /// The task payload (`spec.prompt`); empty => `EmptyPrompt` fast-fail.
    pub prompt: String,
    /// `spec.model` override (`provider/model`), optional.
    pub model: Option<String>,
    /// `spec.agent` preset override (act/build/explore/sandbox), optional.
    pub agent: Option<String>,
}

/// `"namespace/name"` (same spelling as pods).
pub fn agent_key(v: &Value) -> Option<String> {
    object_key(v)
}

/// The bound node (`spec.nodeName`), if any.
pub fn agent_node(v: &Value) -> Option<String> {
    v.pointer("/spec/nodeName")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Extract the [`AgentView`] (name/namespace must exist; phase defaults).
pub fn agent_view(v: &Value) -> Option<AgentView> {
    let name = v.pointer("/metadata/name")?.as_str()?.to_string();
    let namespace = v
        .pointer("/metadata/namespace")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("default")
        .to_string();
    Some(AgentView {
        key: format!("{namespace}/{name}"),
        uid: v
            .pointer("/metadata/uid")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        node_name: agent_node(v),
        phase: v
            .pointer("/status/phase")
            .and_then(Value::as_str)
            .unwrap_or(PHASE_PENDING)
            .to_string(),
        prompt: v
            .pointer("/spec/prompt")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        model: v
            .pointer("/spec/model")
            .and_then(Value::as_str)
            .map(str::to_string),
        agent: v
            .pointer("/spec/agent")
            .and_then(Value::as_str)
            .map(str::to_string),
        name,
        namespace,
    })
}

/// Parse the workspace contract annotation into `(addr, export_path)`:
/// `nfs://<addr>/agent/<name>` -> `("<addr>", "/agent/<name>")` (Q36/Q37).
///
/// Workspace I/O hardening: the value goes through the ONE SSOT parser
/// (`common::workspace::parse_workspace_nfs_url`), never a local
/// `strip_prefix`/`split_once` -- a leaf `..` (`nfs://a/agent/..`) used to
/// pass here and reach the plan as a host path of `<root>/..`, i.e. a
/// sibling workspace that the stage would bind and chmod. Invalid exports
/// (`.`, `..`, empty segments, a one-segment `/agent`, an option-looking
/// addr, control bytes) are `None`: the annotation is not used at all, so
/// the caller falls back to its own validated source instead of mounting
/// an unintended export.
pub fn workspace_nfs_source(v: &Value) -> Option<(String, String)> {
    let raw = v
        .pointer("/metadata/annotations")
        .and_then(|a| a.get(WORKSPACE_ANNOTATION))
        .and_then(Value::as_str)?;
    common::workspace::parse_workspace_nfs_url(raw)
}

/// Terminal fast-fail before spawning (Q37): an empty task prompt is a
/// deterministic misconfiguration, not a hang.
pub fn validate_prompt(view: &AgentView) -> Result<(), &'static str> {
    if view.prompt.trim().is_empty() {
        Err("EmptyPrompt")
    } else {
        Ok(())
    }
}

/// Everything needed to spawn one runner subprocess.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnPlan {
    pub args: Vec<String>,
    /// ADDITIONAL env (inherited process env is kept untouched so the
    /// operator-injected key flows through without ever touching the spec).
    pub envs: Vec<(String, String)>,
    pub workdir: PathBuf,
}

/// Build the headless one-shot invocation (`opencoder run "<prompt>"`).
///
/// Env mapping (Q37): `HOME` = workspace (redirects `~/.opencoder` config +
/// skills + domain files), `XDG_DATA_HOME` = `<workspace>/mem` (session DB
/// persistence), `PATH` = `<workspace>/tools` prepended (operator-shipped
/// tools). `--prompt-file` is passed ONLY when the persona file exists
/// (spec prompt stays the positional task; the file overrides the persona).
pub fn build_spawn_plan(
    view: &AgentView,
    workspace: &Path,
    prompt_file: Option<PathBuf>,
    inherited_path: Option<&str>,
) -> SpawnPlan {
    let mut args: Vec<String> = vec!["run".to_string()];
    args.push("--workdir".to_string());
    args.push(workspace.display().to_string());
    if let Some(m) = &view.model {
        args.push("--model".to_string());
        args.push(m.clone());
    }
    if let Some(a) = &view.agent {
        args.push("--agent".to_string());
        args.push(a.clone());
    }
    if let Some(pf) = &prompt_file {
        args.push("--prompt-file".to_string());
        args.push(pf.display().to_string());
    }
    args.push(view.prompt.clone());
    let data_home = workspace.join("mem");
    let mut envs = vec![
        ("HOME".to_string(), workspace.display().to_string()),
        ("XDG_DATA_HOME".to_string(), data_home.display().to_string()),
    ];
    let path = match inherited_path {
        Some(p) => format!("{}/tools:{p}", workspace.display()),
        None => format!("{}/tools", workspace.display()),
    };
    envs.push(("PATH".to_string(), path));
    SpawnPlan {
        args,
        envs,
        workdir: workspace.to_path_buf(),
    }
}

/// Where the workspace for `name` lives on THIS node: anyhome NFS subpath
/// mount when a source resolves (annotation first, then the runner's
/// anyhome address), else a node-local degraded dir (Q37: memory is then
/// node-local; the warning is logged by the caller).
pub fn workspace_source(
    view_value: &Value,
    anyhome_addr: Option<&str>,
) -> Option<(String, String)> {
    workspace_nfs_source(view_value).or_else(|| {
        let path = common::workspace::agent_workspace_path(
            view_value
                .pointer("/metadata/name")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        )?;
        anyhome_addr.map(|a| (a.to_string(), path))
    })
}

/// A status patch body carrying ONLY the status (agents have no `/status`
/// subresource, Q37). It is sent as a STRATEGIC merge patch so the
/// apiserver upserts the runner-owned `Ready` condition by its merge key
/// (`status/conditions` keyed on `type`) and PRESERVES the scheduler's
/// `Scheduled` and every other condition type -- a plain RFC 7386 merge
/// would replace the whole array (T7.1 review). This is the LOGICAL body:
/// the write-if-changed dedupe compares it verbatim, so the per-write
/// `metadata.resourceVersion` fence is added only on the wire
/// ([`fenced_body`]), never here.
pub fn status_patch(phase: &str, conditions: &[Value]) -> Value {
    json!({"status": {"phase": phase, "conditions": conditions}})
}

/// One `meta/v1.Condition`-shaped entry (mirror of `api::agent::AgentCondition`).
pub fn condition(type_: &str, status: &str, reason: &str, message: &str) -> Value {
    json!({"type": type_, "status": status, "reason": reason, "message": message})
}

/// `metadata.uid` of a live object (empty / missing -> `None`).
pub fn object_uid(v: &Value) -> Option<&str> {
    v.pointer("/metadata/uid")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

/// `metadata.resourceVersion` of a live object (empty / missing -> `None`;
/// the wire RV is a string holding the storage revision, Q10).
pub fn resource_version(v: &Value) -> Option<&str> {
    v.pointer("/metadata/resourceVersion")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

/// `status.phase` of a live object (defaults to `Pending`, api parity).
pub fn phase_of(v: &Value) -> &str {
    v.pointer("/status/phase")
        .and_then(Value::as_str)
        .unwrap_or(PHASE_PENDING)
}

/// Terminal phases (no further transition is driven by the runner).
pub fn is_terminal_phase(phase: &str) -> bool {
    matches!(phase, PHASE_SUCCEEDED | PHASE_FAILED)
}

/// The orphan-reset ECHO (L4): the live object carries exactly the body
/// `agents::reset_orphan` wrote -- `Pending` under `Ready=False` reason
/// `Restarted`. Only this shape is "the loop saw Pending" for the reset
/// marker (`agents_slot::cancel_slot_in`): any other same-instance echo
/// (a lagging `Running` write, a user's own Pending) leaves the marker to
/// its token-fenced TTL, so the marker is never cleared by a write that
/// was not the reset.
pub fn is_reset_echo(v: &Value) -> bool {
    phase_of(v) == PHASE_PENDING
        && v.pointer("/status/conditions")
            .and_then(Value::as_array)
            .is_some_and(|conds| {
                conds.iter().any(|c| {
                    c.get("type").and_then(Value::as_str) == Some(COND_READY)
                        && c.get("reason").and_then(Value::as_str) == Some("Restarted")
                })
            })
}

/// UID fence (T7.1/Q37 review): is `live` still the object instance the
/// view was extracted from? `false` = the name was deleted and recreated
/// under another uid -- the caller must NEVER patch it. An EMPTY view uid
/// (a server that omits uids) cannot be compared; the RV CAS still fences
/// the read -> write window, so it is allowed through.
pub fn same_instance(view: &AgentView, live: &Value) -> bool {
    view.uid.is_empty() || object_uid(live) == Some(view.uid.as_str())
}

/// The WIRE body of one status write: the logical [`status_patch`] plus the
/// `metadata.resourceVersion` CAS precondition the apiserver enforces on a
/// merge / strategic-merge patch (stale RV -> `409`, zero writes). `None`
/// RV = the server projects none (no fence possible; the UID check still
/// ran). `metadata.uid` is deliberately NOT sent: the apiserver does not
/// treat a patched uid as a precondition, so a mismatching uid would be
/// MERGED OVER the live object's identity instead of rejecting the write.
pub fn fenced_body(body: &Value, rv: Option<&str>) -> Value {
    let Some(rv) = rv else {
        return body.clone();
    };
    let mut out = body.clone();
    let root = ensure_root(&mut out);
    let meta = root
        .entry("metadata")
        .or_insert_with(|| json!({}))
        .as_object_mut();
    if let Some(meta) = meta {
        meta.insert("resourceVersion".to_string(), json!(rv));
    }
    out
}

/// `body` as an object for in-place key insertion (status bodies are
/// always objects; a non-object is returned untouched, so no panic).
fn ensure_root(body: &mut Value) -> &mut serde_json::Map<String, Value> {
    if !body.is_object() {
        *body = json!({});
    }
    body.as_object_mut()
        .expect("status body made an object above")
}

/// How the runner subprocess ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitOutcome {
    /// Exited with a code.
    Code(i32),
    /// Killed by the runner (timeout, shutdown).
    Killed,
}

/// Map an exit outcome to the terminal phase (Pod parity: 0 => Succeeded).
pub fn terminal_phase(outcome: ExitOutcome) -> &'static str {
    match outcome {
        ExitOutcome::Code(0) => PHASE_SUCCEEDED,
        ExitOutcome::Code(_) | ExitOutcome::Killed => PHASE_FAILED,
    }
}

/// Conservative session-id contract for anything parsed off the SHARED
/// runner stderr (a sandboxed runner is untrusted input, Q63): ASCII
/// alphanumerics plus `_ . -`, 1..=64 bytes. Everything else — empty,
/// control/escape bytes, whitespace, quotes/braces, non-ASCII, over-long —
/// is treated as "no session id": it never fails an otherwise valid
/// attempt and can never smuggle control sequences or status-breaking text
/// into the Agent condition message.
const SESSION_ID_MAX_LEN: usize = 64;

/// Strict validator behind [`session_id_from_stderr`] (Q63 review).
pub fn valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= SESSION_ID_MAX_LEN
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// Best-effort session-id extraction from the runner's stderr tail.
/// opencoder prints `[session <id>]` to stderr on headless completion.
/// The runner's stderr is SHARED with tool/subagent output (untrusted
/// inside the sandbox, Q63), so the FIRST `[session ...]` marker may be
/// planted by anything the Agent printed: take the FINAL marker that
/// carries a valid id (the completion marker is the last one written).
/// The parsed id is validated byte-exact by [`valid_session_id`] — never
/// trimmed, because whitespace is not part of the contract — and an
/// invalid or missing id yields `None` (no session note), never an error.
pub fn session_id_from_stderr(stderr: &str) -> Option<String> {
    stderr.rmatch_indices("[session ").find_map(|(at, _)| {
        let rest = &stderr[at + "[session ".len()..];
        let end = rest.find(']')?;
        let id = &rest[..end];
        valid_session_id(id).then(|| id.to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(prompt: &str) -> Value {
        serde_json::json!({
            "apiVersion": "init-pro.io/v1", "kind": "Agent",
            "metadata": {"name": "ag-1", "namespace": "default"},
            "spec": {"prompt": prompt}
        })
    }

    #[test]
    fn view_extracts_fields_and_defaults_phase() {
        let v = agent_view(&agent("do it")).unwrap();
        assert_eq!(v.key, "default/ag-1");
        assert_eq!(v.node_name, None);
        assert_eq!(v.phase, PHASE_PENDING);
        assert_eq!(v.prompt, "do it");
        let mut bound = agent("x");
        bound["spec"]["nodeName"] = json!("n1");
        bound["status"] = json!({"phase": "Running"});
        bound["spec"]["model"] = json!("openai/gpt");
        bound["spec"]["agent"] = json!("act");
        let v = agent_view(&bound).unwrap();
        assert_eq!(v.node_name.as_deref(), Some("n1"));
        assert_eq!(v.phase, PHASE_RUNNING);
        assert_eq!(v.model.as_deref(), Some("openai/gpt"));
        assert_eq!(v.agent.as_deref(), Some("act"));
    }

    #[test]
    fn workspace_annotation_parses_nfs_url() {
        let mut a = agent("x");
        a["metadata"]["annotations"] =
            json!({WORKSPACE_ANNOTATION: "nfs://127.0.0.1:11111/agent/ag-1"});
        assert_eq!(
            workspace_nfs_source(&a),
            Some(("127.0.0.1:11111".into(), "/agent/ag-1".into()))
        );
        // Garbage shapes are None, never a panic.
        a["metadata"]["annotations"] = json!({WORKSPACE_ANNOTATION: "http://x/y"});
        assert_eq!(workspace_nfs_source(&a), None);
        a["metadata"]["annotations"] = json!({WORKSPACE_ANNOTATION: "nfs:///agent/x"});
        assert_eq!(workspace_nfs_source(&a), None);
        assert_eq!(workspace_nfs_source(&agent("x")), None);
    }

    /// Workspace I/O hardening: traversal and invalid exports are rejected
    /// HERE (the SSOT parser), so they can never reach the workspace plan
    /// as a host path. A leaf `..` is the sibling-workspace escape; an
    /// interior `..` would mount an unintended export; `/agent` alone would
    /// mount the export root (every workspace).
    #[test]
    fn workspace_annotation_rejects_traversal_and_invalid_exports() {
        let mut a = agent("x");
        for bad in [
            "nfs://h:1/agent/..",
            "nfs://h:1/agent/../other",
            "nfs://h:1/agent/ag-1/..",
            "nfs://h:1/agent/./ag-1",
            "nfs://h:1/agent//ag-1",
            "nfs://h:1/agent/ag\0x",
            "nfs://h:1/agent",
            "nfs://-o:1/agent/ag-1",
            "nfs://h x:1/agent/ag-1",
        ] {
            a["metadata"]["annotations"] = json!({WORKSPACE_ANNOTATION: bad});
            assert_eq!(workspace_nfs_source(&a), None, "accepted {bad:?}");
        }
        // Encoded dots are not decoded by the stack: a literal, contained
        // leaf -- it parses, and the plan keeps it under the mount root.
        a["metadata"]["annotations"] = json!({WORKSPACE_ANNOTATION: "nfs://h:1/agent/%2e%2e"});
        assert_eq!(
            workspace_nfs_source(&a),
            Some(("h:1".into(), "/agent/%2e%2e".into()))
        );
        // The fallback source rejects a `..`/`.` metadata name too (it
        // feeds the node-local dir otherwise).
        a["metadata"]["annotations"] = json!({});
        a["metadata"]["name"] = json!("..");
        assert_eq!(workspace_source(&a, Some("10.0.0.5:2049")), None);
    }

    #[test]
    fn workspace_source_falls_back_to_runner_anyhome_addr() {
        let mut a = agent("x");
        a["metadata"]["name"] = json!("ag-9");
        assert_eq!(workspace_source(&a, None), None);
        assert_eq!(
            workspace_source(&a, Some("10.0.0.5:2049")),
            Some(("10.0.0.5:2049".into(), "/agent/ag-9".into()))
        );
        // Annotation wins over the configured fallback.
        a["metadata"]["annotations"] = json!({WORKSPACE_ANNOTATION: "nfs://h:1/agent/ag-9"});
        assert_eq!(
            workspace_source(&a, Some("10.0.0.5:2049")),
            Some(("h:1".into(), "/agent/ag-9".into()))
        );
    }

    #[test]
    fn empty_prompt_is_rejected() {
        assert_eq!(
            validate_prompt(&agent_view(&agent("")).unwrap()),
            Err("EmptyPrompt")
        );
        assert_eq!(
            validate_prompt(&agent_view(&agent("  ")).unwrap()),
            Err("EmptyPrompt")
        );
        assert!(validate_prompt(&agent_view(&agent("go")).unwrap()).is_ok());
    }

    #[test]
    fn spawn_plan_maps_args_and_env() {
        let mut a = agent("create the file");
        a["spec"]["model"] = json!("openai/o4");
        a["spec"]["agent"] = json!("build");
        let view = agent_view(&a).unwrap();
        let ws = Path::new("/ws/ag-1");
        let plan = build_spawn_plan(&view, ws, Some(ws.join("prompt.md")), Some("/usr/bin"));
        assert_eq!(plan.workdir, ws);
        assert_eq!(
            plan.args,
            vec![
                "run",
                "--workdir",
                "/ws/ag-1",
                "--model",
                "openai/o4",
                "--agent",
                "build",
                "--prompt-file",
                "/ws/ag-1/prompt.md",
                "create the file"
            ]
        );
        assert_eq!(plan.envs[0], ("HOME".into(), "/ws/ag-1".into()));
        assert_eq!(
            plan.envs[1],
            ("XDG_DATA_HOME".into(), "/ws/ag-1/mem".into())
        );
        assert_eq!(
            plan.envs[2],
            ("PATH".into(), "/ws/ag-1/tools:/usr/bin".into())
        );
        // Minimal form: no persona file, no overrides, no inherited PATH.
        let bare = build_spawn_plan(&agent_view(&agent("hi")).unwrap(), ws, None, None);
        assert_eq!(bare.args, vec!["run", "--workdir", "/ws/ag-1", "hi"]);
        assert_eq!(bare.envs[2], ("PATH".into(), "/ws/ag-1/tools".into()));
    }

    #[test]
    fn status_patch_and_condition_shape() {
        let p = status_patch(
            PHASE_RUNNING,
            &[condition(COND_READY, "True", "Running", "runner started")],
        );
        assert_eq!(p["status"]["phase"], "Running");
        assert_eq!(p["status"]["conditions"][0]["type"], "Ready");
        assert_eq!(p["status"]["conditions"][0]["reason"], "Running");
        assert!(
            p.get("metadata").is_none(),
            "the logical dedupe body never carries the changing RV"
        );
    }

    fn live(uid: &str, rv: &str, phase: &str) -> Value {
        json!({
            "metadata": {"name": "ag-1", "namespace": "default", "uid": uid,
                         "resourceVersion": rv},
            "spec": {"prompt": "do it"},
            "status": {"phase": phase, "conditions": [
                {"type": "Scheduled", "status": "True"}
            ]}
        })
    }

    /// T7.1 review: the wire fence is the logical body + the RV
    /// precondition only -- uid is never merged over the live identity,
    /// the status payload is byte-identical, and `None` RV adds nothing.
    #[test]
    fn fenced_body_adds_only_the_rv_precondition() {
        let body = status_patch(
            PHASE_RUNNING,
            &[condition(COND_READY, "True", "Executing", "x")],
        );
        let wire = fenced_body(&body, Some("7"));
        assert_eq!(wire["metadata"], json!({"resourceVersion": "7"}));
        assert_eq!(wire["status"], body["status"]);
        assert_eq!(fenced_body(&body, None), body);
    }

    /// The UID fence: the same uid passes, a recreated same-name object
    /// (another uid) fails, a missing live uid fails closed, and an empty
    /// view uid (server without uids) cannot be compared and passes.
    #[test]
    fn same_instance_is_the_uid_fence() {
        let v = agent_view(&live("uid-1", "1", "Pending")).unwrap();
        assert!(same_instance(&v, &live("uid-1", "9", "Running")));
        assert!(!same_instance(&v, &live("uid-2", "9", "Pending")));
        let mut no_uid = live("uid-1", "1", "Pending");
        no_uid["metadata"].as_object_mut().unwrap().remove("uid");
        assert!(!same_instance(&v, &no_uid));
        let blind = AgentView {
            uid: String::new(),
            ..v
        };
        assert!(same_instance(&blind, &live("uid-2", "9", "Pending")));
    }

    /// L4: only the reset's own body (`Pending` + `Ready=False`/
    /// `Restarted`) is the echo that may clear the reset marker of the SAME
    /// instance; every other Pending shape stays a plain observation.
    #[test]
    fn reset_echo_is_exactly_the_reset_body() {
        let echo = status_patch(
            PHASE_PENDING,
            &[condition(
                COND_READY,
                "False",
                "Restarted",
                "runner restarted while the Agent was Running; re-executing (at-least-once, Q37)",
            )],
        );
        assert!(is_reset_echo(&echo), "the reset's own write");
        let mut lagging = echo.clone();
        lagging["status"]["phase"] = json!(PHASE_RUNNING);
        assert!(
            !is_reset_echo(&lagging),
            "a lagging Running write is not the echo"
        );
        let mut other_reason = echo.clone();
        other_reason["status"]["conditions"][0]["reason"] = json!("RunnerMissing");
        assert!(!is_reset_echo(&other_reason), "another Pending reason");
        let mut other_type = echo.clone();
        other_type["status"]["conditions"][0]["type"] = json!("Bound");
        assert!(!is_reset_echo(&other_type), "another condition type");
        assert!(
            !is_reset_echo(&json!({"status": {"phase": PHASE_PENDING}})),
            "a user's own Pending without the Ready condition"
        );
        assert!(!is_reset_echo(&agent("x")), "no status at all");
    }

    #[test]
    fn live_field_extractors() {
        let v = live("uid-1", "7", PHASE_SUCCEEDED);
        assert_eq!(object_uid(&v), Some("uid-1"));
        assert_eq!(resource_version(&v), Some("7"));
        assert_eq!(phase_of(&v), PHASE_SUCCEEDED);
        assert!(is_terminal_phase(phase_of(&v)));
        assert!(!is_terminal_phase(PHASE_RUNNING));
        let blank = json!({"metadata": {"uid": "", "resourceVersion": ""}});
        assert_eq!(object_uid(&blank), None);
        assert_eq!(resource_version(&blank), None);
        assert_eq!(phase_of(&json!({})), PHASE_PENDING);
    }

    #[test]
    fn exit_outcome_transitions() {
        assert_eq!(terminal_phase(ExitOutcome::Code(0)), PHASE_SUCCEEDED);
        assert_eq!(terminal_phase(ExitOutcome::Code(3)), PHASE_FAILED);
        assert_eq!(terminal_phase(ExitOutcome::Killed), PHASE_FAILED);
    }

    #[test]
    fn session_id_parses_from_stderr_tail() {
        let raw = "some output\n\n\u{1b}[2m[session ab12cd]\u{1b}[0m\nhint";
        assert_eq!(session_id_from_stderr(raw), Some("ab12cd".into()));
        assert_eq!(session_id_from_stderr("nothing here"), None);
        assert_eq!(session_id_from_stderr("[session ]"), None);
    }

    /// Q63 review: the id comes off SHARED runner stderr (untrusted inside
    /// the sandbox) and lands in the Agent status message. Adversarial
    /// shapes must degrade to "no session id", never fail the attempt and
    /// never inject control/quote/over-long text into the condition.
    #[test]
    fn session_id_rejects_adversarial_input() {
        // Accepted: the full charset and the length boundary.
        assert_eq!(
            session_id_from_stderr("[session a-B_9.x]"),
            Some("a-B_9.x".into())
        );
        let max = "s".repeat(64);
        assert_eq!(
            session_id_from_stderr(&format!("[session {max}]")),
            Some(max)
        );
        // Over-long (65) is dropped whole — never truncated into a wrong id.
        let over = "s".repeat(65);
        assert_eq!(session_id_from_stderr(&format!("[session {over}]")), None);
        // Whitespace / control bytes / ANSI escapes (the `[0m` bracket is
        // hit by the `]` scan first, so the ESC reaches the validator).
        for raw in [
            "[session abc def]",
            "[session ab\ncd]",
            "[session ab\u{1b}[0m]",
            "[session ab\u{0}cd]",
            "[session \u{feff}ab]",
            "[session ab\tcd]",
        ] {
            assert_eq!(session_id_from_stderr(raw), None, "raw: {raw:?}");
        }
        // Quotes / separators / unicode: nothing that could reshape the
        // condition message or a downstream JSON/log line.
        for raw in [
            "[session ab\"cd]",
            "[session ab'cd]",
            "[session ab,cd]",
            "[session ab/cd]",
            "[session ab\\cd]",
            "[session ab{cd}]",
            "[session <script>]",
            "[session sé]",
            "[session 中文]",
        ] {
            assert_eq!(session_id_from_stderr(raw), None, "raw: {raw:?}");
        }
        // Malformed / missing markers stay "no id" (no panic, no error).
        for raw in ["[session ", "[session]", "session ab]", "[session ]", ""] {
            assert_eq!(session_id_from_stderr(raw), None, "raw: {raw:?}");
        }
        // The validator is the single gate: only the exact charset passes.
        for (id, ok) in [
            ("a", true),
            ("a-b_c.d", true),
            ("-", true),
            ("", false),
            ("a b", false),
        ] {
            assert_eq!(valid_session_id(id), ok, "id: {id:?}");
        }
    }

    /// Q63 review: the marker comes off SHARED runner stderr, so an Agent
    /// tool echo can plant `[session ...]` before the real completion
    /// line. The FINAL valid marker wins; a marker with trailing/inner
    /// whitespace is invalid (no trimming into a different id).
    #[test]
    fn session_id_takes_the_final_valid_marker() {
        // Planted first, real last: the runner's completion marker wins.
        assert_eq!(
            session_id_from_stderr("tool echo [session planted]\nworking\n[session real-id]"),
            Some("real-id".into())
        );
        // The final marker is invalid => the last VALID one before it.
        assert_eq!(
            session_id_from_stderr("[session good]\n[session bad id]"),
            Some("good".into())
        );
        assert_eq!(
            session_id_from_stderr("[session bad id]\n[session good]"),
            Some("good".into())
        );
        assert_eq!(
            session_id_from_stderr("[session ab ]x[session cd]"),
            Some("cd".into())
        );
        // Whitespace never reaches the validator trimmed away.
        for raw in ["[session ab ]", "[session  ab]", "[session ab\t]"] {
            assert_eq!(session_id_from_stderr(raw), None, "raw: {raw:?}");
        }
        // Only invalid markers => no id at all (no error, no fallback).
        assert_eq!(session_id_from_stderr("[session ]\n[session a b]"), None);
    }
}
