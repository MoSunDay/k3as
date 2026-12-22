//! The per-container pump task (T4.12, Q49/Q50): owns the `RunStream`
//! (the container's one connection), forwards control requests onto it,
//! and translates lifecycle events into registry states.
//!
//! Container stdout/stderr frames are NOT forwarded anywhere: the CRI
//! log file (written by the engine, Q50) is the source for `kubectl
//! logs`. Frames that arrive inside an exec window belong to the exec
//! reply; outside one they are drained.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::time::Duration;

use engine_client::{EngineClient, RunStream, StreamEvent};
use tokio::sync::{mpsc, oneshot};

use super::launch;
use super::registry::Registry;

/// Control requests funneled into the pump (the engine takes ONE
/// connection at a time; everything rides it — Q50).
pub enum Ctrl {
    /// Deliver a signal to the container.
    Signal(i32),
    /// Exec one command; the reply carries merged output + exit code.
    Exec {
        cmd: Vec<String>,
        reply: oneshot::Sender<Result<(i32, String), String>>,
    },
    /// Kill the container: the engine answers Exited 143 + Bye and exits.
    Shutdown,
}

/// Wait for the engine's initial `Run` handshake (`Started` or `Error`) before
/// spawning the steady-state pump. Guarantees `CriBackend::start_container`
/// only returns `Ok(())` once the registry reflects `CONTAINER_RUNNING` (never
/// racing a fast follow-up sync pass while still `CONTAINER_CREATED`).
pub(crate) async fn wait_started(
    registry: &Registry,
    id: &str,
    socket: &Path,
    stream: &mut RunStream,
    child: Child,
    budget: Duration,
) -> Result<Child, String> {
    match tokio::time::timeout(budget, stream.next()).await {
        Ok(Ok(Some(StreamEvent::Started { pid }))) => {
            registry.set_running(id, pid);
            Ok(child)
        }
        Ok(Ok(Some(StreamEvent::Exited { code }))) => {
            registry.set_exited(id, code);
            let _ = stream.send_shutdown().await;
            let _ = launch::reap_offload(child, Duration::from_secs(5)).await;
            let _ = std::fs::remove_file(socket);
            Err(format!("container exited during start (code {code})"))
        }
        Ok(Ok(Some(StreamEvent::Error(message)))) => {
            registry.set_exited(id, 128);
            let _ = stream.send_shutdown().await;
            let _ = launch::reap_offload(child, Duration::from_secs(5)).await;
            let _ = std::fs::remove_file(socket);
            Err(message)
        }
        Ok(Ok(Some(_))) => Ok(child),
        Ok(Ok(None)) => {
            let _ = launch::reap_offload(child, Duration::from_secs(5)).await;
            let _ = std::fs::remove_file(socket);
            registry.set_exited_if_running(id);
            Err("engine closed connection before Started event".to_string())
        }
        Ok(Err(e)) => {
            let _ = launch::reap_offload(child, Duration::from_secs(5)).await;
            let _ = std::fs::remove_file(socket);
            registry.set_exited_if_running(id);
            Err(format!("engine stream error before Started: {e}"))
        }
        Err(_) => {
            let _ = stream.send_shutdown().await;
            let _ = launch::reap_offload(child, Duration::from_secs(5)).await;
            let _ = std::fs::remove_file(socket);
            registry.set_exited_if_running(id);
            Err(format!(
                "engine did not report Started within {}s",
                budget.as_secs()
            ))
        }
    }
}

/// Spawn the pump for a started container. `stream` is the post-`Run`
/// connection; `child` is the engine process, reaped here on teardown.
pub(crate) fn spawn_pump(
    registry: Registry,
    id: String,
    socket: PathBuf,
    mut stream: RunStream,
    child: Child,
) -> mpsc::Sender<Ctrl> {
    let (tx, mut rx) = mpsc::channel::<Ctrl>(8);
    registry.set_engine_pid(&id, child.id());
    tokio::spawn(async move {
        let mut exec: Option<ExecWindow> = None;
        loop {
            tokio::select! {
                ctrl = rx.recv() => {
                    match ctrl {
                        Some(Ctrl::Signal(signo)) => {
                            if stream.send_signal(&id, signo).await.is_err() {
                                break;
                            }
                        }
                        Some(Ctrl::Shutdown) => {
                            let _ = stream.send_shutdown().await;
                            // Exited(143) + Bye arrive on the stream path.
                        }
                        Some(Ctrl::Exec { cmd, reply }) => {
                            if exec.is_some() {
                                let _ = reply.send(Err(
                                    "exec busy: one in-flight exec per engine (Q50)"
                                        .to_string(),
                                ));
                            } else {
                                exec = Some(ExecWindow { reply: Some(reply), out: Vec::new() });
                                if let Err(e) =
                                    stream.send_exec(&id, cmd, Vec::new(), "/".into()).await
                                {
                                    ExecWindow::answer(exec.take(), Err(e.to_string()));
                                }
                            }
                        }
                        None => { // Backend dropped the channel: teardown.
                            let _ = stream.send_shutdown().await;
                        }
                    }
                }
                ev = stream.next() => {
                    match ev {
                        Ok(Some(StreamEvent::Started { pid })) => {
                            registry.set_running(&id, pid);
                        }
                        Ok(Some(StreamEvent::Stdout(_)))
                        | Ok(Some(StreamEvent::Stderr(_))) => {
                            // Container stdio is logged directly to disk; never
                            // let it contaminate an in-flight exec window.
                        }
                        Ok(Some(StreamEvent::ExecStdout(b)))
                        | Ok(Some(StreamEvent::ExecStderr(b))) => {
                            if let Some(w) = exec.as_mut() {
                                w.push(&b);
                            }
                        }
                        Ok(Some(StreamEvent::ExecStarted { .. })) => {}
                        Ok(Some(StreamEvent::ExecExited { code, .. })) => {
                            let window = exec.take();
                            let out = window
                                .as_ref()
                                .map(|w| String::from_utf8_lossy(&w.out).into_owned())
                                .unwrap_or_default();
                            ExecWindow::answer(window, Ok((code, out)));
                        }
                        Ok(Some(StreamEvent::Exited { code })) => {
                            // Natural or signalled exit: answer any exec
                            // with the container's code, then make the
                            // engine exit (Shutdown on the same session).
                            let window = exec.take();
                            let out = window
                                .as_ref()
                                .map(|w| String::from_utf8_lossy(&w.out).into_owned())
                                .unwrap_or_default();
                            ExecWindow::answer(window, Ok((code, out)));
                            registry.set_exited(&id, code);
                            let _ = stream.send_shutdown().await;
                            break;
                        }
                        Ok(Some(StreamEvent::Error(message))) => {
                            ExecWindow::answer(exec.take(), Err(message.clone()));
                            tracing::warn!(
                                target: "init-pro", container = %id, %message,
                                "builtin engine error"
                            );
                        }
                        Ok(None) | Err(_) => break,
                    }
                }
            }
        }
        // Teardown: the engine exits on Bye after Shutdown (EOF here
        // means it already did or died); reap (off the workers -- D, the
        // bounded wait must not park this task's worker), clear socket +
        // registry.
        let _ = launch::reap_offload(child, Duration::from_secs(5)).await;
        let _ = std::fs::remove_file(&socket);
        registry.set_exited_if_running(&id);
        registry.clear_ctrl(&id);
    });
    tx
}

/// A pending exec: frames captured between ExecStarted/ExecExited.
struct ExecWindow {
    reply: Option<oneshot::Sender<Result<(i32, String), String>>>,
    out: Vec<u8>,
}

impl ExecWindow {
    fn push(&mut self, bytes: &[u8]) {
        // Cap merged exec output (no unbounded buffering on a chatty
        // container); like the CRI relay, the tail is what matters.
        const MAX: usize = 1024 * 1024;
        if self.out.len() + bytes.len() <= MAX {
            self.out.extend_from_slice(bytes);
        }
    }

    fn answer(window: Option<Self>, result: Result<(i32, String), String>) {
        if let Some(w) = window {
            if let Some(reply) = w.reply {
                let _ = reply.send(result);
            }
        }
    }
}

/// Probe one engine socket (Q51 shape, tighter budget): `Ok(Some(pid))`
/// on a pause engine, `Ok(None)` on a plain one.
pub(crate) async fn probe(socket: &Path) -> io::Result<Option<u32>> {
    let client = EngineClient::connect(socket).await?;
    tokio::time::timeout(Duration::from_secs(2), client.ping_pid())
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "engine ping timed out"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine_proto::{encode_json, write_frame, Event, FrameKind};
    use std::os::unix::net::UnixListener;

    #[tokio::test]
    async fn container_stdio_never_contaminates_exec_output() {
        let path = std::env::temp_dir().join(format!(
            "pump-exec-iso-{}.sock",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let listener = UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let (mut std_s, _) = listener.accept().unwrap();
            // Read Run request
            let _ = engine_proto::read_frame(&mut std_s).unwrap();
            let started = encode_json(&Event::Started {
                id: "c1".into(),
                pid: 42,
            })
            .unwrap();
            write_frame(&mut std_s, FrameKind::Json, &started).unwrap();
            // Read Exec request
            let _ = engine_proto::read_frame(&mut std_s).unwrap();
            let es = encode_json(&Event::ExecStarted {
                exec_id: "exec-1".into(),
                pid: 43,
            })
            .unwrap();
            write_frame(&mut std_s, FrameKind::Json, &es).unwrap();
            // Interleave noisy container stdout/stderr with genuine exec stdout/stderr
            write_frame(&mut std_s, FrameKind::Stdout, b"NOISY_CONTAINER_LOG\n").unwrap();
            write_frame(&mut std_s, FrameKind::ExecStdout, b"clean-exec-out\n").unwrap();
            write_frame(&mut std_s, FrameKind::Stderr, b"NOISY_CONTAINER_ERR\n").unwrap();
            write_frame(&mut std_s, FrameKind::ExecStderr, b"clean-exec-err\n").unwrap();
            let ee = encode_json(&Event::ExecExited {
                exec_id: "exec-1".into(),
                code: 0,
            })
            .unwrap();
            write_frame(&mut std_s, FrameKind::Json, &ee).unwrap();
            let ex = encode_json(&Event::Exited {
                id: "c1".into(),
                code: 0,
            })
            .unwrap();
            write_frame(&mut std_s, FrameKind::Json, &ex).unwrap();
        });

        let client = EngineClient::connect(&path).await.unwrap();
        let stream = client
            .run(engine_proto::ContainerSpec::new(
                "c1",
                "/",
                vec!["/bin/true".into()],
            ))
            .await
            .unwrap();
        let dummy_child = std::process::Command::new("/bin/true").spawn().unwrap();
        let reg = Registry::default();
        let tx = spawn_pump(reg, "c1".into(), path.clone(), stream, dummy_child);
        let (rtx, rrx) = oneshot::channel();
        tx.send(Ctrl::Exec {
            cmd: vec!["/bin/echo".into()],
            reply: rtx,
        })
        .await
        .unwrap();
        let (code, out) = rrx.await.unwrap().expect("exec ok");
        assert_eq!(code, 0);
        assert_eq!(out, "clean-exec-out\nclean-exec-err\n");
        server.join().unwrap();
        let _ = std::fs::remove_file(&path);
    }

    fn seed_created_entry(reg: &Registry, id: &str, socket: PathBuf) {
        use super::super::registry::{Entry, Proc};
        reg.insert(Entry {
            id: id.into(),
            socket,
            proc: Proc::Container { engine_pid: 0 },
            state: "CONTAINER_CREATED".into(),
            exit_code: None,
            pid: None,
            netns: None,
            ip: None,
            veth: None,
            name: "app".into(),
            namespace: "default".into(),
            uid: "u1".into(),
            attempt: 0,
            labels: Default::default(),
            image: "img".into(),
            pending: None,
            ctrl: None,
        });
    }

    #[tokio::test]
    async fn wait_started_marks_running_and_surfaces_engine_error() {
        let base = std::env::temp_dir().join(format!(
            "pump-wait-started-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));

        // 1) Happy path: Started arrives -> state is CONTAINER_RUNNING before wait_started returns.
        let p_ok = base.with_extension("ok.sock");
        let l_ok = UnixListener::bind(&p_ok).unwrap();
        let srv_ok = std::thread::spawn(move || {
            let (mut s, _) = l_ok.accept().unwrap();
            let _ = engine_proto::read_frame(&mut s).unwrap();
            let started = encode_json(&Event::Started {
                id: "c-ok".into(),
                pid: 4242,
            })
            .unwrap();
            write_frame(&mut s, FrameKind::Json, &started).unwrap();
        });
        let reg = Registry::default();
        seed_created_entry(&reg, "c-ok", p_ok.clone());
        let mut stream = EngineClient::connect(&p_ok)
            .await
            .unwrap()
            .run(engine_proto::ContainerSpec::new(
                "c-ok",
                "/",
                vec!["/bin/true".into()],
            ))
            .await
            .unwrap();
        let dummy = std::process::Command::new("/bin/true").spawn().unwrap();
        let mut child = wait_started(
            &reg,
            "c-ok",
            &p_ok,
            &mut stream,
            dummy,
            Duration::from_secs(2),
        )
        .await
        .expect("wait_started ok");
        assert_eq!(reg.state("c-ok"), Some(("CONTAINER_RUNNING".into(), None)));
        let _ = child.wait();
        srv_ok.join().unwrap();
        let _ = std::fs::remove_file(&p_ok);

        // 2) Error path: Event::Error surfaces Err and transitions out of CONTAINER_CREATED.
        let p_err = base.with_extension("err.sock");
        let l_err = UnixListener::bind(&p_err).unwrap();
        let srv_err = std::thread::spawn(move || {
            let (mut s, _) = l_err.accept().unwrap();
            let _ = engine_proto::read_frame(&mut s).unwrap();
            let ev = encode_json(&Event::Error {
                message: "mount failed".into(),
            })
            .unwrap();
            write_frame(&mut s, FrameKind::Json, &ev).unwrap();
            let _ = engine_proto::read_frame(&mut s);
        });
        seed_created_entry(&reg, "c-err", p_err.clone());
        let mut stream = EngineClient::connect(&p_err)
            .await
            .unwrap()
            .run(engine_proto::ContainerSpec::new(
                "c-err",
                "/",
                vec!["/bin/true".into()],
            ))
            .await
            .unwrap();
        let dummy = std::process::Command::new("/bin/true").spawn().unwrap();
        let err = wait_started(
            &reg,
            "c-err",
            &p_err,
            &mut stream,
            dummy,
            Duration::from_secs(2),
        )
        .await
        .expect_err("wait_started must surface engine error");
        assert!(err.contains("mount failed"), "got {err}");
        assert_eq!(
            reg.state("c-err"),
            Some(("CONTAINER_EXITED".into(), Some(128)))
        );
        srv_err.join().unwrap();
    }
}
