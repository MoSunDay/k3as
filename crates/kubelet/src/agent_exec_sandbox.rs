//! T7.7 (Q63) hardened Agent attempt execution: one engine process per
//! attempt over the sanitized ContainerSpec, per-attempt provider broker,
//! four-way descendant cleanup. Fail-closed: never falls back to the
//! legacy Q37 subprocess path.
//!
//! Long-run hardening (C5/C14): teardown is bounded end to end (H1), the
//! attempt handle kills its engine on drop (H6), the per-attempt dirs are
//! removed after the reap (H4), and repeat Pending failures log at debug
//! (H2 -- `agents.rs` spaces the retries with the backoff curve).
//!
//! Q63 long-run review (wedged NFS): every `std::fs` step of the attempt
//! that may sit behind the workspace mount -- the workspace stage itself
//! (`agent_exec::workspace`, shared with the legacy branch), the policy
//! write, the chmod walk, the control-plane verify, the audit read -- and
//! the per-attempt staging run through `agent_sandbox_plan::workspace::isolated::run_isolated`:
//! a detached thread, a bounded wait, and a quarantine. Second-round review
//! (H1/M1): the workspace steps are ALL keyed by the MOUNT ROOT
//! (`WorkspacePlan::key` -- one NFS server is one key whatever the leaf),
//! held as ONE lease for the whole stage; the per-attempt staging and the
//! teardown's socket/dir removal are keyed by the attempt dir. A timed-out
//! step never completes the attempt: before the Running write it is a
//! Pending outcome with nothing started; after it, the SAME teardown as
//! every pre-session failure revokes the broker and releases the identity
//! (socket, dirs), so the slot guard drops with the attempt. Nothing
//! pretends to kill the kernel-parked worker; it owns paths only, and its
//! key refuses further dispatch until it really returns.
//!
//! Second-round review (L3): the teardown's own filesystem work (socket
//! unlink, attempt-dir removal) is isolated and bounded like every other
//! step (`TeardownBudget::io`, under the attempt key of the Stage pool),
//! and the `Drop` backstop runs its cleanup on a detached thread -- a
//! cancelled or panicking attempt never parks a runtime worker on it.
//!
//! The fenced `Running` status write gates the spawn exactly like the
//! legacy branch (`agent_exec::run_attempt`, Agent status refactor): an
//! unconfirmed PATCH (`Gone` / `Failed`) never starts the broker or the
//! engine, and only `Applied` / `Deduped` proceeds.

use std::path::Path;

use engine_client::EngineClient;
use serde_json::Value;
use tokio::sync::watch;

use crate::agent_broker::{narrow_to_policy, spawn_broker};
use crate::agent_exec::workspace::StagedWorkspace;
use crate::agent_exec::{
    attempt_alive, dedupe_id, fail_cond, patch_if_changed, workspace as ws_stage, PatchOutcome,
    Written, RUNNING_WRITE_REJECTED_MSG,
};
use crate::agent_objects as objs;
use crate::agent_sandbox::{
    hardened_stack_ready, open_workspace_to_sandbox, prepare_sandbox_dirs, sandbox_spec,
    sanitize_attempt_id, sanitize_env, select_sandbox, validate_hardened, SandboxInputs,
    SandboxSelection, BROKER_TARGET,
};
use crate::agent_sandbox_plan::workspace as ws_ctl;
use crate::agent_sandbox_plan::workspace::isolated::{
    self as sbx_io, IoKind, IsolatedError, AUDIT_IO_WAIT_CAP,
};
use crate::agent_sandbox_plan::{
    attempt_dir, attempt_id, audit_denial_count, container_plan, decode_policy, decode_sandbox,
    pending_reason, write_policy_file,
};
use crate::agents::{AgentRecord, AgentRunnerConfig};
use crate::engine::agent_stream::{wait_verdict, SandboxVerdict};
use crate::engine::launch;
use crate::http::HttpJson;
use api::agent_policy::{denial_audit, effective, EffectivePolicy, ToolClass};

/// The teardown plane of one attempt -- the handle with its drop backstop,
/// the bounded end-to-end teardown and its budget -- split off for the
/// file-size budget (H1/H6/H4/L3).
#[path = "agent_exec_sandbox_teardown.rs"]
mod teardown_plane;
use teardown_plane::{teardown, Attempt, TEARDOWN_BUDGET};
// Budget/report shapes the test modules assert on (re-exported for `use super::*`).
#[cfg(test)]
use teardown_plane::{
    TeardownBudget, TeardownReport, BYE_GRACE, DRAIN_GRACE, REAP_GRACE, TEARDOWN_IO_GRACE,
};

/// H2 (C14): `true` when the last status body written for this Agent is
/// already Pending with this `reason` -- a REPEAT failure, logged at debug
/// instead of warn (`agents.rs` spaces the retries out with the backoff).
async fn is_repeat_pending(written: &Written, view: &objs::AgentView, reason: &str) -> bool {
    written
        .lock()
        .await
        .get(&dedupe_id(view))
        .is_some_and(|body| pending_reason(body) == Some(reason))
}

/// H2 (C14): the log shape of one Pending outcome -- `warn` the first time
/// the Agent is seen Pending with `reason` (actionable: which stack piece
/// is missing), `debug` on every repeat. The backoff curve in `agents.rs`
/// bounds how often this runs at all.
async fn warn_first_pending<F: FnOnce()>(
    written: &Written,
    view: &objs::AgentView,
    reason: &str,
    warn: F,
) {
    if is_repeat_pending(written, view, reason).await {
        tracing::debug!(target: "init-pro", agent = %view.key, reason,
            "T7.7 Agent stays Pending (repeat; C14 backoff)");
    } else {
        warn();
    }
}

/// Hardened-path branch of [`crate::agent_exec::run_attempt`]. `None` =
/// not a hardened Agent (caller continues the legacy path) or cancelled
/// (same as legacy -- including a PRE-spawn cancel, T7.7 no-overlap review:
/// no Running write, no broker, no engine). `Some((phase, condition))` =
/// terminal/observable outcome. Fail-closed (Q63): every failure returns
/// a condition, never a silent legacy subprocess.
pub(crate) async fn try_hardened(
    client: &HttpJson,
    cfg: &AgentRunnerConfig,
    written: &Written,
    record: &AgentRecord,
    keep_going: &mut watch::Receiver<bool>,
) -> Option<(&'static str, Value)> {
    let view = &record.view;
    // T7.7 no-overlap review: a pre-cancelled attempt leaves no trace.
    if !attempt_alive(keep_going) {
        tracing::debug!(target: "init-pro", agent = %view.key,
            "sandboxed attempt cancelled before it started; nothing written, nothing started");
        return None;
    }
    let require_hardened = cfg
        .sandbox
        .as_ref()
        .map(|n| n.require_hardened)
        .unwrap_or(false);
    let sandbox = match decode_sandbox(&record.raw) {
        None => None, // legacy Q37 path (unless the node mandates hardening)
        Some(Err(e)) => return Some((objs::PHASE_FAILED, fail_cond("SandboxSpecInvalid", &e))),
        Some(Ok(s)) => Some(s),
    };
    let policy = match decode_policy(&record.raw) {
        Some(Err(e)) => return Some((objs::PHASE_FAILED, fail_cond("PolicySpecInvalid", &e))),
        Some(Ok(p)) => Some(p),
        None => None,
    };
    // T7.7 D7 (Q63): the containment stack = sandbox config + staged
    // HARDENED agent-runner (the gated in-process runner). The legacy
    // opencode runner binary is NOT required here (review fix): the
    // hardened path never spawns it.
    let node_ready = hardened_stack_ready(cfg.sandbox.is_some(), cfg.hardened_runner_bin.is_some());
    let node_cfg = match select_sandbox(sandbox.as_ref(), node_ready, require_hardened) {
        // Node mandates hardening but this Agent has no spec.sandbox:
        // refuse BEFORE the legacy spawn could ever run (T7.7, Q63).
        SandboxSelection::RequiredRefused(msg) => {
            warn_first_pending(written, view, "SandboxRequired", || {
                tracing::warn!(target: "init-pro", agent = %view.key,
                    "T7.7 node mandates hardened sandboxes but the Agent has no spec.sandbox (Q63)")
            })
            .await;
            return Some((objs::PHASE_PENDING, fail_cond("SandboxRequired", &msg)));
        }
        // Stay Pending (retried by the loop); NO fallback (Q63). `Invalid`
        // is exactly "hardened request + containment stack incomplete"
        // (`select_sandbox`), so the stack fields belong to THIS warn.
        SandboxSelection::Invalid(msg) => {
            warn_first_pending(written, view, "SandboxUnavailable", || {
                tracing::warn!(
                    target: "init-pro", agent = %view.key,
                    sandbox_config = cfg.sandbox.is_some(),
                    hardened_agent_runner = cfg.hardened_runner_bin.is_some(),
                    "T7.7 containment stack incomplete (Q63); hardened Agents stay Pending"
                )
            })
            .await;
            return Some((objs::PHASE_PENDING, fail_cond("SandboxUnavailable", &msg)));
        }
        SandboxSelection::NotSelected => return None, // defensive: never maps here
        SandboxSelection::Selected => match cfg.sandbox.as_ref() {
            Some(n) => n,
            None => {
                return Some((
                    objs::PHASE_PENDING,
                    fail_cond(
                        "SandboxUnavailable",
                        "node sandbox config missing (Q63); no fallback",
                    ),
                ))
            }
        },
    };
    // `Selected` is only reachable with a decoded spec (the select_sandbox
    // contract); re-bind it for the effective-policy computation below.
    let Some(sandbox) = sandbox else {
        return Some((
            objs::PHASE_PENDING,
            fail_cond(
                "SandboxUnavailable",
                "hardened spec lost after selection (Q63); no fallback",
            ),
        ));
    };
    let attempt = attempt_id(view);
    let eff = match effective(&node_cfg.baseline, policy.as_ref(), &sandbox) {
        Ok(eff) => eff,
        Err(v) => {
            let reason = v.reason();
            tracing::warn!(
                target: "init-pro", agent = %view.key, violation = %reason,
                audit = %denial_audit(&view.key, &attempt, ToolClass::Custom, "spec", &reason),
                "T7.7 policy violation — deterministic deny (Q63)"
            );
            return Some((objs::PHASE_FAILED, fail_cond("PolicyViolation", &reason)));
        }
    };
    // Workspace: the SAME bounded stage as the legacy path
    // (`agent_exec::workspace`, second-round review H1/M1) -- root mkdir,
    // probe, (re)mount, scaffold under ONE lease keyed by the MOUNT ROOT.
    // A quarantined root is refused by the acquire at once (Pending
    // `WorkspaceIOBusy`), a hung step quarantines the root (Pending
    // `WorkspaceIOTimeout`), a transient verdict is retryable Pending, and
    // only a deterministic failure is terminal (observable parity of the
    // historical `Workspace*Failed` shapes). Every later workspace step
    // below (policy write, chmod walk, audit read) is keyed by the SAME
    // `ws_plan.key`, so one wedged root stops them all.
    let source = objs::workspace_source(&record.raw, cfg.anyhome_addr.as_deref());
    let ws_plan = match ws_stage::plan_workspace(
        &cfg.data_dir,
        source.as_ref().map(|(addr, _)| addr.as_str()),
        source.as_ref().map_or("", |(_, path)| path.as_str()),
        &view.name,
    ) {
        Ok(plan) => plan,
        // Workspace I/O hardening: a traversal/invalid export is terminal
        // BEFORE any bind/chmod/scaffold -- fail-closed, no fallback.
        Err(e) => return e.pending(&cfg.data_dir),
    };
    let staged = match ws_stage::stage_workspace(
        &ws_plan,
        &ws_stage::default_mount_bin(),
        cfg.sandbox_io_wait,
    )
    .await
    {
        Ok(staged) => staged,
        Err(e) => return e.pending(&ws_plan.key),
    };
    let ws_key = ws_plan.key.clone();
    let ws_host = &staged.host;
    if source.is_none() {
        tracing::warn!(target: "init-pro", agent = %view.key, "node-local workspace");
    }
    // T7.7 D7 (Q63): the effective policy rides the workspace at
    // `/workspace/.init-pro/policy.json` (camelCase wire form, Q10) as an
    // operator-visible copy. The runner executes a second copy staged in
    // the attempt-private rootfs, so shared/NFS writers cannot swap policy.
    // Q63 long-run review: the write is `std::fs` behind a possibly wedged
    // NFS mount -- isolated + bounded, never inline on the runtime thread
    // (H1/M1: keyed by the mount root like every workspace step).
    let policy_outcome = {
        let (ws, eff) = (ws_host.to_path_buf(), eff.clone());
        sbx_io::run_isolated(
            ws_key.clone(),
            IoKind::Workspace,
            cfg.sandbox_io_wait,
            move || write_policy_file(&ws, &eff),
        )
        .await
    };
    match policy_outcome {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => {
            // Post-stage ESTALE/EIO: the mount went stale under the write
            // (anyhome restarted) -- retryable, nothing started yet.
            if let Some(out) = transient_workspace_pending("policy write", &e) {
                tracing::debug!(target: "init-pro", agent = %view.key, error = %e,
                    "sandbox policy write transient; retrying");
                return Some(out);
            }
            tracing::warn!(target: "init-pro", agent = %view.key, error = %e,
                "sandbox policy file write failed");
            return Some((
                objs::PHASE_FAILED,
                fail_cond("PolicyWriteFailed", &e.to_string()),
            ));
        }
        Err(e) => return pending_io(&e, IoKind::Workspace, "policy write", &ws_key),
    }
    // Q63 long-run review: a previous attempt of THIS id whose staging
    // worker has not returned still owns the attempt identity (dirs,
    // engine/broker sockets) -- it is never reused behind a live worker.
    let attempt_key = attempt_dir(&cfg.data_dir, &attempt);
    if let Some(e) = sbx_io::preflight(&attempt_key, IoKind::Stage) {
        tracing::debug!(target: "init-pro", agent = %view.key, key = %attempt_key.display(),
            reason = ?e, "sandbox identity not dispatchable; no Running write (Q63)");
        return pending_io(&e, IoKind::Stage, "sandbox staging", &attempt_key);
    }
    // T7.7 no-overlap review: re-check after the workspace stage (NFS
    // mount, scaffold, chmod walk, policy) -- a cancel that landed
    // meanwhile is not answered with a Running write.
    if !attempt_alive(keep_going) {
        tracing::debug!(target: "init-pro", agent = %view.key,
            "sandboxed attempt cancelled during the workspace stage; no Running write, nothing started");
        return None;
    }
    let running = objs::status_patch(
        objs::PHASE_RUNNING,
        &[objs::condition(
            objs::COND_READY,
            "True",
            "Executing",
            "sandboxed runner started",
        )],
    );
    // Agent status refactor: the SAME fenced-Running gate as the legacy
    // branch (`agent_exec::run_attempt`). Without an owned, observable
    // Running status nothing would drive or clean up the attempt, so an
    // unconfirmed PATCH (deleted / re-created => `Gone`; rejected or
    // unreachable => `Failed`) must not start the broker (credentials) or
    // the engine (Q63). The outer executor writes the returned Pending
    // outcome, so no second patch is issued here.
    let outcome = patch_if_changed(client, written, view, &running).await;
    if !outcome.is_confirmed() {
        tracing::warn!(target: "init-pro", agent = %view.key, outcome = ?outcome,
            "sandboxed Running status write not confirmed; no broker or engine started");
        return match outcome {
            // Deleted / re-created mid-flight: nothing left to patch.
            PatchOutcome::Gone => None,
            // Retryable: stay Pending (the loop backs off, Q37 at-least-once).
            _ => Some((
                objs::PHASE_PENDING,
                fail_cond("StatusWriteRejected", RUNNING_WRITE_REJECTED_MSG),
            )),
        };
    }
    // T7.7 no-overlap review: immediately before the broker (credentials)
    // and the engine -- the Running round-trip is a cancellation window
    // too. Nothing is torn down here because nothing was started yet;
    // every later pre-spawn exit goes through `abandoned` (`run_engine`).
    if !attempt_alive(keep_going) {
        tracing::debug!(target: "init-pro", agent = %view.key,
            "sandboxed attempt cancelled after the Running write; no broker, no engine started");
        return None;
    }
    // From here every failure path must tear the attempt down (AS4/AS6).
    let broker = match node_cfg.broker.clone() {
        // T7.7 D8 (Q63): the broker enforces the EFFECTIVE ops (operator
        // allowlist ∩ spec narrowing) — the sandboxed runner is untrusted.
        Some(bcfg) => match spawn_broker(
            narrow_to_policy(bcfg, &eff.provider_operations),
            &cfg.data_dir,
            &view.key,
            &attempt,
        )
        .await
        {
            Ok(h) => Some(h),
            Err(e) => {
                return Some((
                    objs::PHASE_FAILED,
                    fail_cond("BrokerSpawnFailed", &e.to_string()),
                ))
            }
        },
        None => None,
    };
    let socket = launch::engine_dir(&cfg.data_dir).join(format!("{attempt}.sock"));
    let mut spawned = Attempt {
        id: attempt,
        socket,
        data_dir: cfg.data_dir.clone(),
        child: None,
        broker,
    };
    run_engine(cfg, &eff, &staged, view, &mut spawned, keep_going).await
}

/// Post-stage workspace I/O verdict (Q63 long-run review): an ESTALE/EIO/
/// timeout THROUGH the mount (anyhome restarted under the pinned mount) is
/// a RETRYABLE Pending under the stage's own transient reason -- a terminal
/// `Failed` here could never be undone by the healed server, so the Agent
/// would stay dead until an operator edit. Deterministic errors (EACCES,
/// EROFS, a control-plane violation) keep the caller's terminal shape: the
/// verdict is the SAME `is_transient_io` the workspace stage uses, so a
/// stale mount is classified identically before and after the stage.
/// Crate-visible for the pure verdict case in `agent_exec_sandbox_io_tests`.
pub(crate) fn transient_workspace_pending(
    what: &str,
    e: &std::io::Error,
) -> Option<(&'static str, Value)> {
    ws_stage::is_transient_io(e).then(|| {
        (
            objs::PHASE_PENDING,
            fail_cond(
                "WorkspaceIOTransient",
                &format!("{what}: {e} (server settling?; retrying)"),
            ),
        )
    })
}

/// T7.7 no-overlap review: a cancel that landed while the attempt was
/// staging (after the broker and/or the dirs exist, before the engine
/// session) exits through the SHARED teardown -- broker revoked, socket +
/// per-attempt dirs removed (AS4), a spawned engine killed and reaped
/// (H6) -- and abandons the attempt exactly like a mid-flight cancel
/// (`None`). The `attempt_alive` gates of [`run_engine`] all end here.
async fn abandoned(spawned: &mut Attempt) -> Option<(&'static str, Value)> {
    let report = teardown(spawned, None, false, TEARDOWN_BUDGET).await;
    tracing::debug!(target: "init-pro", attempt = %spawned.id,
        dirs_removed = report.dirs_removed,
        "sandboxed attempt cancelled before the engine session; torn down");
    None
}

/// Engine spawn + event loop + shared teardown for one attempt. Split off
/// `try_hardened` so each stays readable; same return contract.
async fn run_engine(
    cfg: &AgentRunnerConfig,
    eff: &EffectivePolicy,
    staged: &StagedWorkspace,
    view: &objs::AgentView,
    spawned: &mut Attempt,
    keep_going: &mut watch::Receiver<bool>,
) -> Option<(&'static str, Value)> {
    let (ws_host, ws_key) = (&staged.host, &staged.key);
    // Shared fail-closed mapping for every pre-session engine failure.
    async fn spawn_failed(spawned: &mut Attempt, msg: String) -> Option<(&'static str, Value)> {
        teardown(spawned, None, false, TEARDOWN_BUDGET).await;
        Some((objs::PHASE_FAILED, fail_cond("SandboxSpawnFailed", &msg)))
    }
    // Q63 long-run review: an I/O step that did not return under its bound
    // gets the SAME teardown as every pre-session failure -- the broker
    // (credentials) is revoked, the socket + attempt dirs are removed, so
    // the identity is released exactly once and the slot guard drops with
    // the attempt -- and the attempt stays Pending (retryable). The
    // detached worker owns paths only; nothing pretends to kill it.
    async fn spawn_pending(
        spawned: &mut Attempt,
        e: &IsolatedError,
        kind: IoKind,
        what: &str,
        key: &Path,
    ) -> Option<(&'static str, Value)> {
        teardown(spawned, None, false, TEARDOWN_BUDGET).await;
        pending_io(e, kind, what, key)
    }
    if !attempt_alive(keep_going) {
        return abandoned(spawned).await;
    }
    // Q63 D7 runner staging: argv[0] is the HARDENED agent-runner (the
    // gated in-process tool registry), staged from
    // `<data>/bin/agent-runner` (or INIT_PRO_AGENT_HARDENED_RUNNER_BIN).
    // `/runner` lives INSIDE the private rootfs (a ro bind is noexec and
    // could never run it; see the fn doc); ONLY the runner file + its ELF
    // loader/DT_NEEDED closure are staged — never the override's whole
    // parent dir. The legacy opencode CLI is NOT argv[0].
    let Some(runner_host) = cfg.hardened_runner_bin.clone() else {
        return spawn_failed(
            spawned,
            "hardened agent-runner not staged (Q63); no fallback".to_string(),
        )
        .await;
    };
    let runner_base = runner_host
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "agent-runner".to_string());
    // Q63 long-run review: staging is `std::fs` (skeleton, runner copy +
    // ELF closure, fsync) -- isolated + bounded under the ATTEMPT identity
    // (the attempt dir). A hung step tears the attempt down (the broker is
    // revoked by the shared teardown) and quarantines the id, so the next
    // attempt of the same object never reuses the dirs/sockets behind the
    // live worker; the same check runs before the Running write.
    let stage_key = attempt_dir(&cfg.data_dir, &spawned.id);
    let staging = {
        let (data_dir, id, runner, eff) = (
            cfg.data_dir.clone(),
            spawned.id.clone(),
            runner_host.clone(),
            eff.clone(),
        );
        sbx_io::run_isolated(
            stage_key.clone(),
            IoKind::Stage,
            cfg.sandbox_io_wait,
            move || stage_attempt(&data_dir, &id, &runner, &eff),
        )
        .await
    };
    let (rootfs, scratch) = match staging {
        Ok(Ok(pair)) => pair,
        Ok(Err(e)) => return spawn_failed(spawned, format!("stage hardened sandbox: {e}")).await,
        Err(e) => {
            return spawn_pending(spawned, &e, IoKind::Stage, "sandbox staging", &stage_key).await
        }
    };
    if !attempt_alive(keep_going) {
        return abandoned(spawned).await;
    }
    // Q63 long-run review: the chmod walk and the control-plane re-verify
    // are `std::fs` THROUGH the (possibly NFS) workspace -- ONE isolated +
    // bounded step under the workspace key (H1/M1: the MOUNT ROOT the stage
    // leased; a root quarantined by the stage's own timeout refuses this
    // dispatch at once). The `prompt.md` stat is gone: the stage's scaffold
    // worker already reported it (`staged.prompt_file`).
    let prompt_file = staged.prompt_file.clone();
    let opened = {
        let ws = ws_host.to_path_buf();
        sbx_io::run_isolated(
            ws_key.clone(),
            IoKind::Workspace,
            cfg.sandbox_io_wait,
            move || {
                // Q63: the workspace is a designated writable surface for the
                // sandbox uid; open it (best-effort, NFS modes are server-side
                // — Q36). The rootfs itself stays root-owned so writes outside
                // workspace/scratch must fail for the non-root identity (AS2).
                open_workspace_to_sandbox(&ws);
                // Q63: the chmod walk must have left the node-owned `.init-pro`
                // control plane intact (0755 dir, 0644 policy, 0666 reply/audit).
                // Re-verify AFTER the walk and BEFORE the sandbox exists: any
                // drift fails closed (the policy the runner loads must be the
                // bytes this attempt wrote — never a symlink/renamed entry the
                // sandbox planted).
                ws_ctl::verify(&ws)?;
                Ok::<_, std::io::Error>(())
            },
        )
    }
    .await;
    match opened {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            // Post-stage ESTALE/EIO through the chmod walk / verify: the
            // SAME teardown as every pre-session failure (the broker's
            // credentials are revoked), then a retryable Pending -- the
            // healed server picks it up on the next attempt.
            if let Some(out) = transient_workspace_pending("workspace open", &e) {
                tracing::debug!(target: "init-pro", agent = %view.key, error = %e,
                    "sandbox workspace open transient; torn down and retrying");
                teardown(spawned, None, false, TEARDOWN_BUDGET).await;
                return Some(out);
            }
            return spawn_failed(spawned, format!("workspace control plane: {e}")).await;
        }
        Err(e) => {
            return spawn_pending(spawned, &e, IoKind::Workspace, "workspace open", ws_key).await
        }
    }
    let (argv, plan_envs) = container_plan(view, prompt_file.as_deref(), &runner_base, &spawned.id);
    // Q63: the runner sees the IN-CONTAINER broker endpoint, never the
    // host path (invisible inside the private mount namespace).
    let env = sanitize_env(
        &plan_envs,
        spawned.broker.as_ref().map(|_| Path::new(BROKER_TARGET)),
    );
    let spec = sandbox_spec(&SandboxInputs {
        attempt_id: spawned.id.clone(),
        rootfs,
        eff: eff.clone(),
        workspace_host: ws_host.to_path_buf(),
        scratch_host: scratch,
        // Q63: staged above (the `None` case failed closed before any spawn).
        runner_host: Some(runner_host),
        broker_socket: spawned.broker.as_ref().map(|b| b.socket_path.clone()),
        argv,
        env,
        hostname: Some(sanitize_attempt_id(&view.name)),
    });
    if let Err(e) = validate_hardened(&spec) {
        teardown(spawned, None, false, TEARDOWN_BUDGET).await;
        return Some((objs::PHASE_FAILED, fail_cond("SandboxSpecInvalid", &e)));
    }
    // Stale socket from a previous run of the same object id: best-effort
    // unlink (spawn_engine does not; the broker does its own).
    let _ = std::fs::remove_file(&spawned.socket);
    // T7.7 no-overlap review: immediately before the engine process --
    // staging the runner ELF and the policy can take a while, and no
    // process is started for an attempt whose object is gone.
    if !attempt_alive(keep_going) {
        return abandoned(spawned).await;
    }
    match launch::spawn_engine(&spawned.socket, false, false) {
        Ok(child) => spawned.child = Some(child),
        Err(e) => return spawn_failed(spawned, e.to_string()).await,
    }
    if let Err(e) = launch::wait_socket(&spawned.socket).await {
        return spawn_failed(spawned, e.to_string()).await;
    }
    let client = match EngineClient::connect(&spawned.socket).await {
        Ok(c) => c,
        Err(e) => return spawn_failed(spawned, e.to_string()).await,
    };
    // T7.7 no-overlap review: the engine boot above is another window; a
    // cancelled attempt gets no container session at all (the engine is
    // torn down through the same path as every pre-session failure).
    if !attempt_alive(keep_going) {
        return abandoned(spawned).await;
    }
    let mut stream = match client.run(spec).await {
        Ok(s) => s,
        Err(e) => return spawn_failed(spawned, e.to_string()).await,
    };
    let (verdict, stderr) =
        wait_verdict(&mut stream, &spawned.id, cfg.exec_timeout, keep_going).await;
    let natural = matches!(verdict, SandboxVerdict::Exited(_));
    let attempt = spawned.id.clone();
    teardown(spawned, Some(&mut stream), !natural, TEARDOWN_BUDGET).await;
    let session_note = objs::session_id_from_stderr(&stderr)
        .map(|s| format!("; session {s}"))
        .unwrap_or_default();
    // flush its last line at exit). The read is `std::fs` through the
    // (possibly NFS) workspace, so it is isolated + bounded like every
    // other workspace step (Q63 long-run review) -- under a SHORTER cap:
    // being advisory it must never delay the terminal status write by the
    // full step wait. A refused read (quarantined workspace, saturated
    // registry) just omits the note; the verdict never depends on it.
    let audit_note = {
        let (ws, attempt_for_worker) = (ws_host.to_path_buf(), attempt.clone());
        match sbx_io::run_isolated(
            ws_key.clone(),
            IoKind::Workspace,
            cfg.sandbox_io_wait.min(AUDIT_IO_WAIT_CAP),
            move || audit_denial_count(&ws, &attempt_for_worker),
        )
        .await
        {
            Ok(Some(n)) if n > 0 => {
                tracing::warn!(
                    target: "init-pro", attempt = %attempt, denials = n,
                    "T7.7 gate denials recorded in the workspace audit (advisory, Q63)"
                );
                format!(" (audit: {n} denials [advisory])")
            }
            Ok(_) => String::new(),
            Err(e) => {
                tracing::debug!(target: "init-pro", attempt = %attempt, error = ?e,
                    "T7.7 audit read skipped (advisory, Q63; the workspace key is quarantined)");
                String::new()
            }
        }
    };
    match verdict {
        SandboxVerdict::Cancelled => None, // deleted mid-flight
        SandboxVerdict::Timeout => Some((
            objs::PHASE_FAILED,
            fail_cond("ExecTimeout", "attempt exceeded budget"),
        )),
        SandboxVerdict::Error(msg) => Some((
            objs::PHASE_FAILED,
            fail_cond("RunnerFailed", &format!("engine error: {msg}")),
        )),
        SandboxVerdict::Exited(0) => Some((
            objs::PHASE_SUCCEEDED,
            objs::condition(
                objs::COND_READY,
                "True",
                "Completed",
                &format!("exit 0{session_note}{audit_note}"),
            ),
        )),
        SandboxVerdict::Exited(code) => Some((
            objs::PHASE_FAILED,
            fail_cond(
                "RunnerFailed",
                &format!("exit {code}{session_note}{audit_note}"),
            ),
        )),
    }
}

#[cfg(test)] // H1/H6 teardown-helper cases split out (file size limit)
#[path = "agent_exec_sandbox_lifecycle_tests.rs"]
mod lifecycle_tests;

/// The isolated-steps seam of the hardened attempt (Q63 long-run review;
/// split off for the file-size budget): the Pending shape of a step that
/// did not complete and the per-attempt staging closure.
#[path = "agent_exec_sandbox_io.rs"]
mod io_steps;
use io_steps::{pending_io, stage_attempt};

#[cfg(test)] // Q63 long-run review: the wedged-workspace cases (file size limit)
#[path = "agent_exec_sandbox_io_tests.rs"]
mod io_tests;
