//! One Agent execution attempt (TODO **T7.1** Phase B / B1, Q37): the
//! workspace stage ([`workspace`]: the per-address NFS root mount + the
//! scaffold, ONE bounded isolation keyed by the mount root -- second-round
//! review H1/M1), the subprocess wait
//! (timeout + delete-kill), and the merge-patch plumbing. Split from
//! [`crate::agents`] so the loops file and this file each stay under the
//! 400-line cap. Pure helpers for the argv/env mapping live in
//! [`crate::agent_objects`]. The status write-back (write-if-changed
//! dedupe + the UID/resourceVersion-fenced strategic PATCH, Q37 review)
//! lives in the nested [`status`] module and is re-exported here.
//!
//! Q63 env hygiene on the legacy (non-sandbox) path: the runner is an
//! UNSANDBOXED opencoder/tool process, so the node-operator/broker env
//! (`INIT_PRO_*`: per-attempt broker credential/upstream/header/ops,
//! sandbox mandate switches, runner overrides, node join token, ...) is
//! filtered out by `legacy_command`. Q35/Q37 user provider env
//! (`OPENAI_API_KEY`, ...) and the normal PATH/HOME stay inherited -- never
//! a full `env_clear`.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::watch;

use crate::agent_objects as objs;
use crate::agents::AgentRunnerConfig;
use crate::http::HttpJson;

/// Status write-back (write-if-changed dedupe, [`PatchOutcome`], the UID +
/// resourceVersion-fenced strategic PATCH). Split into its own module for
/// the file-size cap; re-exported so every caller keeps the historical
/// `crate::agent_exec::{...}` paths (the hardened branch included).
#[path = "agent_status.rs"]
pub mod status;

pub use status::{fail_cond, patch_if_changed, PatchOutcome, Written};
// Crate-visible only (they were `pub(crate)` before the split): a `pub use`
// could not re-export them past the crate boundary.
pub(crate) use status::{dedupe_id, forget_non_pending_claim, RUNNER_MISSING_MSG};

/// Why a legacy attempt that could not publish `Running` stays Pending:
/// without an owned, observable Running status nothing would drive (or
/// clean up) the execution, so it must not start (Q37 review).
pub(crate) const RUNNING_WRITE_REJECTED_MSG: &str =
    "Running status write was rejected or unreachable; no execution started (retrying)";

/// Reserved platform env namespace (Q63 hygiene): every `INIT_PRO_*`
/// variable is a node-operator/broker knob -- the per-attempt broker
/// credential / upstream / header / ops (`INIT_PRO_AGENT_BROKER_*`), the
/// in-container broker socket, the sandbox mandate switches, the
/// runner-binary overrides, the node join token, ... The legacy Q37 runner
/// is an UNSANDBOXED opencoder/tool process, so it must inherit NONE of
/// them: Q35 keeps credentials out of the spec precisely because the runner
/// reads provider keys from its own inherited env, which is exactly the
/// channel an operator credential must never ride. Q35/Q37 user provider
/// env (`OPENAI_API_KEY`, `OPENROUTER_API_KEY`, ...) and normal PATH/HOME
/// live outside this namespace and stay inherited (never a full
/// `env_clear`).
const NODE_OPERATOR_ENV_PREFIX: &str = "INIT_PRO_";

/// Is `name` a node-operator/broker-internal env var the legacy runner must
/// never inherit? Pure (T7.1/Q37 + Q63 hygiene).
pub(crate) fn is_node_operator_env(name: &str) -> bool {
    name.starts_with(NODE_OPERATOR_ENV_PREFIX)
}

/// The subset of `inherited` that must be removed from the legacy runner
/// env. Pure, order-preserving (deterministic for tests and logs).
pub(crate) fn node_operator_env_names(
    inherited: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> Vec<std::ffi::OsString> {
    inherited
        .into_iter()
        .map(|(name, _)| name)
        .filter(|name| is_node_operator_env(&name.to_string_lossy()))
        .collect()
}

/// Remove every node-operator/broker-internal variable found in
/// `inherited` from `cmd` (Q63 hygiene). Nothing else is touched: the child
/// keeps the Q35/Q37 provider env and the normal PATH/HOME etc.
pub(crate) fn strip_node_operator_env(
    cmd: &mut tokio::process::Command,
    inherited: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) {
    for name in node_operator_env_names(inherited) {
        cmd.env_remove(name);
    }
}

/// Build the legacy (non-sandbox) Q37 runner command: own process group
/// (C6), piped stdio, the spawn-plan env, and the Q63 env hygiene above.
/// Split out so the env contract is unit-testable without a workspace, a
/// runner binary, or a live node env.
pub(crate) fn legacy_command(
    runner: &Path,
    plan: &objs::SpawnPlan,
    inherited: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(runner);
    cmd.args(&plan.args)
        .current_dir(&plan.workdir)
        // C6: the runner leads its own process group so the tools/subagents
        // it spawns can be killed as a unit on timeout/cancel (kill_on_drop
        // only ever reaches the direct child).
        .process_group(0)
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    strip_node_operator_env(&mut cmd, inherited);
    for (k, v) in &plan.envs {
        cmd.env(k, v);
    }
    cmd
}

/// T7.7 no-overlap review: whether the attempt may still proceed -- the
/// pre-spawn gate of [`run_attempt`] (and of the hardened branch). A plain
/// `borrow()`, NEVER `borrow_and_update()`: a gate must not mark a
/// cancellation as SEEN, or the verdict loops (which poll `changed()`)
/// would miss a cancel landing between a gate and the spawn and the
/// process would run to completion uncancellable. Pure.
pub(crate) fn attempt_alive(keep_going: &watch::Receiver<bool>) -> bool {
    *keep_going.borrow()
}

/// One full attempt: workspace -> spawn -> wait -> terminal condition.
/// Returns the terminal `(phase, condition)`, or `None` when the object
/// was deleted mid-flight (nothing left to patch) -- or when the attempt
/// was cancelled BEFORE it spawned (T7.7 no-overlap review: a pre-spawn
/// cancel leaves no Running write and no process behind).
pub(crate) async fn run_attempt(
    client: &HttpJson,
    cfg: &AgentRunnerConfig,
    written: &Written,
    record: &crate::agents::AgentRecord, // pub(crate) type
    keep_going: &mut watch::Receiver<bool>,
) -> Option<(&'static str, Value)> {
    let view = &record.view;
    // T7.7 no-overlap review: a PRE-cancelled attempt (the DELETED /
    // unbind / re-create was signalled before this task got to run)
    // writes nothing and starts nothing -- not even a Failed verdict for
    // an empty prompt, which would land on the replacement instance.
    if !attempt_alive(keep_going) {
        tracing::debug!(target: "init-pro", agent = %view.key,
            "attempt cancelled before it started; nothing written, nothing spawned");
        return None;
    }
    // A new attempt only ever starts from an observed `Pending`, so a
    // cached non-Pending body of this instance is provably stale (a user
    // reset, or a cancelled attempt that never wrote its terminal body).
    // Forget it BEFORE any write: the dedupe would otherwise answer
    // `Deduped` for the early Failed verdict below (re-attempted every
    // scan) or for the Running gate (broker/engine start while the live
    // object still reads Pending). One real fenced PATCH per attempt start.
    forget_non_pending_claim(written, view).await;
    if let Err(reason) = objs::validate_prompt(view) {
        return Some((
            objs::PHASE_FAILED,
            fail_cond(reason, "spec.prompt is empty; nothing to execute"),
        ));
    }
    // T7.7 (Q63): hardened Agents never take the legacy direct-subprocess
    // path — the sandbox branch owns them end-to-end (fail-closed).
    if let Some(outcome) =
        crate::agent_exec_sandbox::try_hardened(client, cfg, written, record, keep_going).await
    {
        return Some(outcome);
    }
    // T7.7 no-overlap review: the hardened branch also yields `None` for a
    // cancelled attempt -- that must never fall through to a RunnerMissing
    // verdict or a workspace mount for an object that is gone.
    if !attempt_alive(keep_going) {
        tracing::debug!(target: "init-pro", agent = %view.key,
            "attempt cancelled before the legacy branch; nothing written, nothing spawned");
        return None;
    }
    // Q63 review: reachable when the hardened containment stack is ready
    // but THIS Agent is legacy (no spec.sandbox) and the node does not
    // mandate hardening. The hardened path never needs the legacy binary,
    // so the run-loop gate no longer holds such Agents back; say why and
    // stay Pending (retryable) instead of silently doing nothing.
    let Some(runner) = cfg.runner_bin.as_ref() else {
        return Some((
            objs::PHASE_PENDING,
            fail_cond("RunnerMissing", RUNNER_MISSING_MSG),
        ));
    };
    // Second-round review (H1/M1): the workspace stage -- root mkdir,
    // probe, (re)mount, scaffold -- runs as ONE bounded isolation keyed by
    // the MOUNT ROOT (`agent_exec::workspace`), shared with the hardened
    // branch. A step that did not return, a refused dispatch or a transient
    // verdict is a RETRYABLE Pending (the loop's backoff spaces the
    // retries); only a deterministic failure is terminal under the
    // historical `Workspace*Failed` shapes.
    let source = objs::workspace_source(&record.raw, cfg.anyhome_addr.as_deref());
    let ws_plan = match workspace::plan_workspace(
        &cfg.data_dir,
        source.as_ref().map(|(addr, _)| addr.as_str()),
        source.as_ref().map_or("", |(_, path)| path.as_str()),
        &view.name,
    ) {
        Ok(plan) => plan,
        // Workspace I/O hardening: a traversal/invalid export is terminal
        // and never reaches a bind/chmod/scaffold (the data dir is only the
        // log key of an unparseable source).
        Err(e) => return e.pending(&cfg.data_dir),
    };
    let staged = match workspace::stage_workspace(
        &ws_plan,
        &workspace::default_mount_bin(),
        cfg.sandbox_io_wait,
    )
    .await
    {
        Ok(staged) => staged,
        Err(e) => return e.pending(&ws_plan.key),
    };
    let ws = &staged.host;
    if source.is_none() {
        tracing::warn!(target: "init-pro", agent = %view.key,
            "no workspace source (no annotation, no --anyhome-addr); using node-local dir");
    }
    // T7.7 no-overlap review: re-check after the workspace stage (the NFS
    // mount and the scaffold can take seconds) -- a cancel that landed
    // meanwhile must not be answered with a Running write.
    if !attempt_alive(keep_going) {
        tracing::debug!(target: "init-pro", agent = %view.key,
            "attempt cancelled during the workspace stage; no Running write, nothing spawned");
        return None;
    }
    // Running: from here the attempt is observable. The write is UID + RV
    // fenced (`patch_if_changed`) and gates the spawn (Q37 review): an
    // unconfirmed Running status -- rejected, unreachable, deleted (404)
    // or re-created under another uid -- must never start an execution,
    // since nothing would own its status or its cleanup afterwards.
    let running = objs::status_patch(
        objs::PHASE_RUNNING,
        &[objs::condition(
            objs::COND_READY,
            "True",
            "Executing",
            "runner started",
        )],
    );
    let outcome = patch_if_changed(client, written, view, &running).await;
    if !outcome.is_confirmed() {
        tracing::warn!(target: "init-pro", agent = %view.key, outcome = ?outcome,
            "Running status write not confirmed; no execution started");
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
    // T7.7 no-overlap review: immediately before the spawn -- the Running
    // round-trip (re-read + PATCH) is a cancellation window too. A cancel
    // that landed there abandons the attempt like a mid-flight one
    // (`None`): no process is started for an object that is gone, unbound
    // or being replaced. (`borrow()` leaves the observation in place for
    // the verdict loop, so a cancel landing after THIS line is still seen.)
    if !attempt_alive(keep_going) {
        tracing::debug!(target: "init-pro", agent = %view.key,
            "attempt cancelled after the Running write; no process spawned");
        return None;
    }
    // `prompt.md` presence was observed by the stage's scaffold worker --
    // never by an inline stat through the (possibly wedged) mount.
    let plan = objs::build_spawn_plan(view, ws, staged.prompt_file, None);
    // Q63 hygiene: the legacy runner is NOT sandboxed, so the node-side
    // broker/operator env must not leak into it (see `legacy_command`).
    let mut cmd = legacy_command(runner, &plan, std::env::vars_os());
    // C6: spawn up front so the group id survives the wait future being
    // dropped on timeout/cancel (the dropped future owns the Child).
    let child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            return Some((
                objs::PHASE_FAILED,
                fail_cond("RunnerError", &format!("spawn {runner:?}: {e}")),
            ));
        }
    };
    let started = wait_runner(cfg, child, keep_going).await;
    match started {
        Verdict::Cancelled => None, // deleted mid-flight
        Verdict::Timeout => Some((
            objs::PHASE_FAILED,
            fail_cond(
                "ExecTimeout",
                &format!(
                    "execution exceeded {}s and was killed",
                    cfg.exec_timeout.as_secs()
                ),
            ),
        )),
        Verdict::Done(Err(e)) => Some((objs::PHASE_FAILED, fail_cond("RunnerError", &e))),
        Verdict::Done(Ok(out)) => {
            let session = objs::session_id_from_stderr(&String::from_utf8_lossy(&out.stderr));
            let session_note = session
                .map(|s| format!("; session {s}"))
                .unwrap_or_default();
            if out.status.success() {
                Some((
                    objs::PHASE_SUCCEEDED,
                    objs::condition(
                        objs::COND_READY,
                        "True",
                        "Completed",
                        &format!("exit 0{session_note}"),
                    ),
                ))
            } else {
                let code = out.status.code().unwrap_or(-1);
                Some((
                    objs::PHASE_FAILED,
                    fail_cond("RunnerFailed", &format!("exit {code}{session_note}")),
                ))
            }
        }
    }
}

/// How one attempt ended.
#[derive(Debug)]
enum Verdict {
    Done(Result<std::process::Output, String>),
    Timeout,
    Cancelled,
}

/// Wait for the subprocess under BOTH the attempt timeout and the deletion
/// kill switch (`kill_on_drop` does the killing when the future is dropped).
async fn verdict(
    cfg: &AgentRunnerConfig,
    wait_fut: impl std::future::Future<Output = Result<std::process::Output, String>>,
    keep_going: &mut watch::Receiver<bool>,
) -> Verdict {
    let awaited = async {
        tokio::pin!(wait_fut);
        loop {
            tokio::select! {
                r = &mut wait_fut => break Verdict::Done(r),
                res = keep_going.changed() => match res {
                    Ok(()) if !*keep_going.borrow_and_update() => break Verdict::Cancelled,
                    Ok(()) => continue,
                    // All senders gone: nobody can cancel; wait it out.
                    Err(_) => break Verdict::Done(wait_fut.await),
                },
            }
        }
    };
    match tokio::time::timeout(cfg.exec_timeout, awaited).await {
        Ok(v) => v,
        Err(_) => Verdict::Timeout,
    }
}

/// Hard cap on kept runner output per stream (C6): only the tail matters
/// (the session id and the failure diagnostics); mirrors
/// `engine/agent_stream.rs` STDERR_CAP.
const OUTPUT_CAP: usize = 64 * 1024;

/// Wait for an already spawned runner under both budgets (see [`verdict`])
/// and, on Timeout/Cancelled, SIGKILL its whole process group (C6).
async fn wait_runner(
    cfg: &AgentRunnerConfig,
    mut child: tokio::process::Child,
    keep_going: &mut watch::Receiver<bool>,
) -> Verdict {
    let pgid = group_of(child.id());
    let wait_fut = async move {
        // C6: drain both pipes concurrently, keeping only their tails, so a
        // chatty runner cannot grow node memory without bound.
        let (stdout, stderr) = tokio::try_join!(
            read_tail(child.stdout.take()),
            read_tail(child.stderr.take())
        )
        .map_err(|e| format!("wait: {e}"))?;
        let status = child.wait().await.map_err(|e| format!("wait: {e}"))?;
        Ok::<std::process::Output, String>(std::process::Output {
            status,
            stdout,
            stderr,
        })
    };
    let started = verdict(cfg, wait_fut, keep_going).await;
    if matches!(started, Verdict::Timeout | Verdict::Cancelled) {
        // kill_on_drop signalled the direct child only; the tools and
        // subagents it spawned share its pgid and are killed here (C6).
        if let Some(pgid) = pgid {
            kill_group(pgid).await;
        }
    }
    started
}

/// Budget for the group-kill helper below (C6).
const KILL_WAIT: Duration = Duration::from_secs(5);

/// The runner's process-group id (C6): under `process_group(0)` the child's
/// pgid equals its pid; `None` when no id was reported or it is not pid_t-sized.
fn group_of(pid: Option<u32>) -> Option<i32> {
    pid.and_then(|p| i32::try_from(p).ok())
}

/// SIGKILL a whole process group (C6) through `kill(1)` with a negated pgid
/// (`kill -s KILL -- -<pgid>`). The crate's nix features (fs/user/mount) do
/// not compile in `nix::sys::signal::killpg`, and the raw libc call is not
/// allowed by the crate's code-safety lint, so the standard tool does the
/// same job from the kubelet's own process group. Bounded + kill-on-drop; a
/// group that is already gone is a no-op. Groups <= 1 are never ours to
/// signal (defense in depth against a placeholder id).
async fn kill_group(pgid: i32) {
    if pgid <= 1 {
        return;
    }
    let target = format!("-{pgid}");
    let res = tokio::time::timeout(
        KILL_WAIT,
        tokio::process::Command::new("kill")
            .args(["-s", "KILL", "--", &target])
            .kill_on_drop(true)
            .output(),
    )
    .await;
    match res {
        Ok(Ok(out)) if out.status.success() => {}
        Ok(Ok(out)) => tracing::debug!(target: "init-pro", pgid, status = %out.status,
            "runner process group kill (C6): nothing left to signal or kill(1) refused"),
        Ok(Err(e)) => tracing::warn!(target: "init-pro", pgid, error = %e,
            "runner process group kill (C6): kill(1) unavailable; runner tools may survive the attempt"),
        Err(_) => tracing::warn!(target: "init-pro", pgid,
            "runner process group kill (C6) timed out"),
    }
}

/// Read `stream` to EOF keeping only its last [`OUTPUT_CAP`] bytes (C6).
/// `None` (no pipe) is an empty capture.
async fn read_tail<R: AsyncRead + Unpin>(stream: Option<R>) -> std::io::Result<Vec<u8>> {
    let (mut stream, mut chunk) = match stream {
        Some(s) => (s, [0u8; 8192]),
        None => return Ok(Vec::new()),
    };
    let mut kept = Vec::new();
    loop {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Ok(kept);
        }
        push_tail(&mut kept, &chunk[..n], OUTPUT_CAP);
    }
}

/// Append `chunk` to `kept`, keeping only the last `cap` bytes (pure; C6).
fn push_tail(kept: &mut Vec<u8>, chunk: &[u8], cap: usize) {
    kept.extend_from_slice(chunk);
    let overflow = kept.len().saturating_sub(cap);
    if overflow > 0 {
        kept.copy_within(overflow.., 0);
        kept.truncate(cap);
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn view_with(key: &str, uid: &str) -> objs::AgentView {
        objs::AgentView {
            key: key.to_string(),
            uid: uid.to_string(),
            name: "n".to_string(),
            namespace: "d".to_string(),
            node_name: None,
            phase: "Pending".to_string(),
            prompt: String::new(),
            model: None,
            agent: None,
        }
    }

    #[test]
    fn dedupe_id_is_uid_scoped_so_recreated_names_rewrite() {
        let a = view_with("d/n", "uid-1");
        let same = view_with("d/n", "uid-1");
        let recreated = view_with("d/n", "uid-2");
        assert_eq!(dedupe_id(&a), dedupe_id(&same));
        assert_ne!(dedupe_id(&a), dedupe_id(&recreated));
    }

    #[test]
    fn fail_cond_is_a_false_ready_condition() {
        let c = fail_cond("RunnerFailed", "exit 3");
        assert_eq!(c["type"], "Ready");
        assert_eq!(c["status"], "False");
        assert_eq!(c["reason"], "RunnerFailed");
        assert_eq!(c["message"], "exit 3");
    }

    #[test]
    fn exec_timeout_env_overrides_default() {
        let cfg =
            AgentRunnerConfig::new("http://127.0.0.1:1".into(), "n".into(), PathBuf::from("/d"));
        assert_eq!(
            cfg.exec_timeout,
            crate::agents::exec_timeout_from_env().unwrap_or(crate::agents::DEFAULT_EXEC_TIMEOUT)
        );
    }
}

/// The Agent WORKSPACE STAGE of both exec paths (T7.4/Q36, C6, Q63
/// long-run review, second-round review H1/M1), split off for the
/// file-size budget; the surface is re-exported above.
#[path = "agent_exec_workspace.rs"]
pub(crate) mod workspace;

#[cfg(test)] // C6 legacy-exec bounded capture / process-group kill cases
#[path = "agent_exec_c6_tests.rs"]
mod c6_tests;

#[cfg(test)] // Q63 legacy-env hygiene: node operator/broker env never inherited
#[path = "agent_exec_env_tests.rs"]
mod env_tests;
