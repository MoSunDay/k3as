//! Exec orchestration (T4.12, Q50): one in-flight `nsrun::exec_into`
//! relay per engine. Output rides the connection's kinds 2/3 untagged
//! (single in-flight makes tags unnecessary); the JSON delimiters are
//! `ExecStarted`/`ExecExited`.

use std::io;
use std::os::unix::net::UnixStream;
use std::time::Duration;

use engine_proto::{encode_json, Event, FrameKind};
use nsrun::{ExecProc, ExecSpec, Output};

use crate::wire::write_polled;

/// Non-blocking pump slice: `run_one` multiplex-polls exec pipes via `poll(2)`.
const EXEC_SLICE: Duration = Duration::ZERO;
/// Monotonic exec ids: `exec-<n>`; the kubelet only matches them back.
pub(crate) fn next_exec_id(seq: &mut u64) -> String {
    *seq += 1;
    format!("exec-{seq}")
}

/// Container security context inherited by every exec into that container
/// (uid/gid, capability bounding mask, no_new_privs, cgroup dir, default env).
pub(crate) struct ExecContext {
    pub env: Vec<String>,
    pub uid: u32,
    pub gid: u32,
    pub caps: u64,
    pub no_new_privs: bool,
    pub cgroup_dir: Option<std::path::PathBuf>,
}

/// Build the `nsrun::ExecSpec` carrying the container's security context.
pub(crate) fn build_spec(
    child_pid: u32,
    argv: Vec<String>,
    env: Vec<String>,
    workdir: String,
    ctx: &ExecContext,
) -> ExecSpec {
    // `pid_t` is i32 on linux; the engine never names libc itself.
    let mut spec = ExecSpec::new(child_pid as i32, argv);
    spec.env = if env.is_empty() { ctx.env.clone() } else { env };
    spec.cwd = workdir.into();
    spec.uid = ctx.uid;
    spec.gid = ctx.gid;
    spec.caps = ctx.caps;
    spec.no_new_privs = ctx.no_new_privs;
    spec.cgroup_dir = ctx.cgroup_dir.clone();
    spec
}

/// Starts the relay for a container `child_pid` inheriting `ctx`.
pub(crate) fn start(
    child_pid: u32,
    argv: Vec<String>,
    env: Vec<String>,
    workdir: String,
    ctx: &ExecContext,
) -> io::Result<ExecProc> {
    let spec = build_spec(child_pid, argv, env, workdir, ctx);
    nsrun::exec_into(&spec)
}

/// What a pump pass produced.
pub(crate) enum Progress {
    /// Nothing happened this slice.
    Idle,
    /// The exec finished; the `ExecExited` frame was already sent.
    Done,
}

/// Pumps one slice of the running exec: raw output frames first, then the
/// `ExecExited` delimiter when the relay reaped. `Err` means the peer
/// stopped reading (the session drops the exec).
pub(crate) fn pump(
    exec_id: &str,
    proc: &mut ExecProc,
    stream: &mut UnixStream,
) -> io::Result<Progress> {
    loop {
        match proc.next_event(EXEC_SLICE) {
            Ok(Some(Output::Stdout(bytes))) => {
                write_polled(stream, &raw_frame(FrameKind::ExecStdout, &bytes))?;
            }
            Ok(Some(Output::Stderr(bytes))) => {
                write_polled(stream, &raw_frame(FrameKind::ExecStderr, &bytes))?;
            }
            Ok(Some(Output::Exited(code))) => {
                let event = Event::ExecExited {
                    exec_id: exec_id.to_string(),
                    code,
                };
                send_event(stream, &event)?;
                return Ok(Progress::Done);
            }
            Ok(None) => return Ok(Progress::Idle),
            Err(_) => {
                // A broken relay is still a finished exec: report it.
                let event = Event::ExecExited {
                    exec_id: exec_id.to_string(),
                    code: 125,
                };
                send_event(stream, &event)?;
                return Ok(Progress::Done);
            }
        }
    }
}

fn raw_frame(kind: FrameKind, payload: &[u8]) -> Vec<u8> {
    let mut v = (payload.len() as u32).to_le_bytes().to_vec();
    v.push(kind.as_u8());
    v.extend_from_slice(payload);
    v
}

fn send_event(stream: &mut UnixStream, event: &Event) -> io::Result<()> {
    let payload = encode_json(event).map_err(|e| io::Error::other(format!("encode: {e}")))?;
    write_polled(stream, &raw_frame(FrameKind::Json, &payload))
}

#[cfg(test)]
mod tests {
    #[test]
    fn exec_ids_are_monotonic() {
        let mut seq = 0u64;
        assert_eq!(super::next_exec_id(&mut seq), "exec-1");
        assert_eq!(super::next_exec_id(&mut seq), "exec-2");
    }

    #[test]
    fn build_spec_inherits_container_uid_gid_caps_and_cgroup() {
        let ctx = super::ExecContext {
            env: vec!["A=1".into()],
            uid: 1000,
            gid: 2000,
            caps: 0,
            no_new_privs: true,
            cgroup_dir: Some("/sys/fs/cgroup/init-pro/c1".into()),
        };
        let spec = super::build_spec(99, vec!["/bin/id".into()], vec![], "/work".into(), &ctx);
        assert_eq!(spec.pid, 99);
        assert_eq!(spec.env, vec!["A=1"]);
        assert_eq!(spec.uid, 1000);
        assert_eq!(spec.gid, 2000);
        assert_eq!(spec.caps, 0);
        assert!(spec.no_new_privs);
        assert_eq!(
            spec.cgroup_dir.as_deref(),
            Some(std::path::Path::new("/sys/fs/cgroup/init-pro/c1"))
        );
    }
}
