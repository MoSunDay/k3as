//! T7.7 (Q63) provider-broker server lifecycle: the per-attempt Unix
//! listener, BOUNDED concurrent connection service, explicit backpressure,
//! and revoke/`Drop` cancellation of every in-flight and queued connection.
//! Split from `agent_broker.rs` to respect the file-size budget; the policy
//! and wire helpers (allowlist, upstream request, reply decoding) live there.
//!
//! Q63 lifecycle contract: the accept task owns the listener and the only
//! long-lived clone of the credential-bearing config (an `Arc` shared with
//! at most [`MAX_CONCURRENT_CONNECTIONS`] + [`MAX_QUEUED_CONNECTIONS`]
//! bounded children). `revoke`/`Drop` stop acceptance, abort those children
//! (dropping their configs and upstream TCP streams) and confirm termination
//! within a bounded wait, so no credential-owning task is left detached.

use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{oneshot, OwnedSemaphorePermit, Semaphore};
use tokio::task::{JoinHandle, JoinSet};

use super::{
    accept_error_is_fatal, broker_socket_path, parse_upstream, safe_credential_value, safe_token,
    serve_conn, valid_operation, BrokerConfig, Upstream, ACCEPT_RETRY_DELAY, CONN_READ_TIMEOUT,
};

/// Connections served at once (each holds at most one upstream TCP stream).
/// Q63: the accept loop must never serialize concurrent provider/subagent
/// calls behind one slow exchange, but it must not spawn unboundedly either.
pub(crate) const MAX_CONCURRENT_CONNECTIONS: usize = 8;
/// Connections that may WAIT for a serve permit; beyond this the broker
/// denies immediately instead of growing the task set without bound.
pub(crate) const MAX_QUEUED_CONNECTIONS: usize = 8;
/// Queued connections are denied after this even if no permit frees up
/// (explicit backpressure with a bounded lifecycle).
pub(crate) const QUEUE_WAIT: Duration = Duration::from_secs(5);
/// Bounded wait for the accept task (and its aborted children) to confirm
/// termination after revoke.
pub(crate) const REVOKE_GRACE: Duration = Duration::from_secs(2);
/// Fallback bound after `abort()`; tasks are dropped at their next yield,
/// and this is only a last-resort watchdog.
pub(crate) const REVOKE_ABORT_GRACE: Duration = Duration::from_millis(500);
/// Bounded drain of the aborted per-connection children inside the accept
/// task, so revoke can CONFIRM (not just request) their termination.
pub(crate) const CHILD_DRAIN_GRACE: Duration = Duration::from_secs(1);
/// Explicit deny reply for a saturated broker (never blocks the accept loop).
const BUSY_REPLY: &str = "{\"ok\":false,\"error\":\"broker busy\"}";

/// A running per-attempt broker. Dropping the handle revokes the socket AND
/// aborts the accept task (and with it every in-flight/queued connection
/// task, their configs and upstream streams); [`BrokerHandle::revoke`] does
/// the same while confirming termination within a bounded wait.
pub struct BrokerHandle {
    pub socket_path: PathBuf,
    inner: Option<BrokerInner>,
}

/// The revocable half, `Option`al so `revoke(self)` can take ownership even
/// though `BrokerHandle` also implements `Drop` (no move-out-of-Drop).
struct BrokerInner {
    shutdown: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl BrokerHandle {
    /// Revoke explicitly (idempotent; `Drop` does the same best-effort).
    /// Stops acceptance, aborts every in-flight and queued connection, and
    /// waits a bounded time for the accept task to confirm the children are
    /// dropped, so no credential-owning task outlives this call in practice.
    pub async fn revoke(mut self) {
        let stopped = match self.inner.take() {
            Some(inner) => {
                let BrokerInner { shutdown, mut task } = inner;
                let _ = shutdown.send(());
                // The accept task confirms by returning: it aborts its children
                // and drains them (bounded) before it finishes.
                let confirmed = tokio::time::timeout(REVOKE_GRACE, &mut task).await.is_ok();
                if confirmed {
                    true
                } else {
                    // Watchdog only: an aborted task drops its JoinSet, which
                    // aborts every child (and with it the config/stream Arcs).
                    task.abort();
                    tokio::time::timeout(REVOKE_ABORT_GRACE, &mut task)
                        .await
                        .is_ok()
                }
            }
            None => true,
        };
        if !stopped {
            tracing::warn!(target: "init-pro", socket = %self.socket_path.display(),
                "broker revoke could not confirm task termination (bounded fallback)");
        }
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

impl Drop for BrokerHandle {
    fn drop(&mut self) {
        // Abort is observed at the task's next yield: dropping the accept
        // task drops its JoinSet, which aborts every child and with it the
        // shared config/credential Arcs and the upstream TCP streams.
        if let Some(inner) = self.inner.take() {
            let _ = inner.shutdown.send(());
            inner.task.abort();
        }
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

/// Spawn: `<data_dir>/run/agent-broker/` (0o700, root-owned), socket
/// `<attempt>.sock` mode 0o666 (the sandbox uid must be able to connect).
pub async fn spawn_broker(
    cfg: BrokerConfig,
    data_dir: &Path,
    agent: &str,
    attempt: &str,
) -> std::io::Result<BrokerHandle> {
    spawn_broker_bounded(cfg, data_dir, agent, attempt, CONN_READ_TIMEOUT).await
}

/// [`spawn_broker`] with an explicit per-connection read budget (C7); the
/// production entry point above pins it to [`CONN_READ_TIMEOUT`].
pub(crate) async fn spawn_broker_bounded(
    cfg: BrokerConfig,
    data_dir: &Path,
    agent: &str,
    attempt: &str,
    read_budget: Duration,
) -> std::io::Result<BrokerHandle> {
    let invalid = |msg: String| std::io::Error::new(std::io::ErrorKind::InvalidInput, msg);
    let up = parse_upstream(&cfg.upstream_url).map_err(invalid)?;
    if !safe_token(&cfg.credential_header) {
        return Err(invalid("credential header is not a safe token".to_string()));
    }
    if !safe_credential_value(&cfg.credential_value) {
        return Err(invalid(
            "credential value must be printable ASCII without CR/LF or control characters"
                .to_string(),
        ));
    }
    if let Some(op) = cfg
        .allowed_operations
        .iter()
        .find(|op| !valid_operation(op))
    {
        let msg = format!("allowed operation is not a safe path token: {op}");
        return Err(invalid(msg));
    }
    let dir = data_dir.join("run").join("agent-broker");
    std::fs::create_dir_all(&dir)?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    let socket_path = broker_socket_path(&dir, attempt)?;
    let _ = std::fs::remove_file(&socket_path); // stale socket from a crashed attempt
    let listener = UnixListener::bind(&socket_path)?;
    // connect(2) on a Unix socket needs WRITE on the socket inode, and the
    // sandbox runs as an unprivileged uid: a fresh socket keeps the umask
    // default (r-x for group/other), so the runner inside could only get
    // EACCES. The dir stays root 0o700 (nothing else is reachable), and
    // the node bind-mounts exactly this one file into the attempt at
    // BROKER_TARGET — the operation allowlist is the access control.
    std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o666))?;
    let (shutdown, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(run_broker(
        listener,
        Arc::new(cfg),
        Arc::new(up),
        Arc::<str>::from(agent),
        Arc::<str>::from(attempt),
        read_budget,
        socket_path.clone(),
        shutdown_rx,
    ));
    Ok(BrokerHandle {
        socket_path,
        inner: Some(BrokerInner { shutdown, task }),
    })
}

/// The accept task. One task per attempt; every accepted connection becomes
/// a child of the bounded [`JoinSet`], so breaking the loop aborts them all.
#[allow(clippy::too_many_arguments)] // 8 = listener + shared identity + budgets
async fn run_broker(
    listener: UnixListener,
    cfg: Arc<BrokerConfig>,
    up: Arc<Upstream>,
    agent: Arc<str>,
    attempt: Arc<str>,
    read_budget: Duration,
    socket_path: PathBuf,
    mut shutdown: oneshot::Receiver<()>,
) {
    let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNECTIONS));
    let mut serving: JoinSet<()> = JoinSet::new();
    loop {
        // Reap finished children so `len()` reflects live capacity.
        while serving.try_join_next().is_some() {}
        tokio::select! {
            _ = &mut shutdown => break,
            accepted = listener.accept() => match accepted {
                Ok((conn, _)) => {
                    match permits.clone().try_acquire_owned() {
                        Ok(permit) => {
                            serving.spawn(serve_connection(
                                conn, permit, cfg.clone(), up.clone(), agent.clone(),
                                attempt.clone(), read_budget,
                            ));
                        }
                        // Backpressure: a bounded queue of waiters; beyond it
                        // the connection is denied without spawning a task.
                        Err(_) if serving.len()
                            < MAX_CONCURRENT_CONNECTIONS + MAX_QUEUED_CONNECTIONS =>
                        {
                            serving.spawn(serve_queued(
                                conn, permits.clone(), cfg.clone(), up.clone(), agent.clone(),
                                attempt.clone(), read_budget,
                            ));
                        }
                        Err(_) => deny_busy(conn),
                    }
                }
                // C7: only a listener that can never accept again ends the
                // loop; transient errors are retried after a backoff
                // instead of killing the broker for the rest of the attempt.
                Err(e) if accept_error_is_fatal(&e) => {
                    tracing::debug!(target: "init-pro", error = %e,
                        "broker accept loop ended (C7)");
                    break;
                }
                Err(e) => {
                    tracing::debug!(target: "init-pro", error = %e,
                        "broker transient accept error (C7); retrying");
                    tokio::time::sleep(ACCEPT_RETRY_DELAY).await;
                }
            },
        }
    }
    drop(listener);
    // Q63 teardown: abort in-flight AND queued children, then confirm their
    // futures were dropped (which drops the config Arcs and TCP streams).
    serving.abort_all();
    let drained = tokio::time::timeout(CHILD_DRAIN_GRACE, async {
        while serving.join_next().await.is_some() {}
    })
    .await
    .is_ok();
    if !drained {
        tracing::warn!(target: "init-pro", socket = %socket_path.display(),
            "broker children did not confirm termination within the drain budget");
    }
    drop(serving); // JoinSet::drop aborts any remainder
    let _ = std::fs::remove_file(&socket_path);
}

/// One admitted connection: holds its permit for the whole exchange, so the
/// upstream TCP stream and the reply write stay bounded by the read/write/
/// exchange budgets and by abort.
async fn serve_connection(
    conn: UnixStream,
    permit: OwnedSemaphorePermit,
    cfg: Arc<BrokerConfig>,
    up: Arc<Upstream>,
    agent: Arc<str>,
    attempt: Arc<str>,
    read_budget: Duration,
) {
    let _permit = permit;
    serve_conn(conn, &cfg, &up, &agent, &attempt, read_budget).await;
}

/// One queued connection: waits at most [`QUEUE_WAIT`] for a permit, then is
/// denied with the explicit busy reply (bounded lifecycle).
async fn serve_queued(
    conn: UnixStream,
    permits: Arc<Semaphore>,
    cfg: Arc<BrokerConfig>,
    up: Arc<Upstream>,
    agent: Arc<str>,
    attempt: Arc<str>,
    read_budget: Duration,
) {
    let permit = match tokio::time::timeout(QUEUE_WAIT, permits.acquire_owned()).await {
        Ok(Ok(permit)) => permit,
        _ => return deny_busy(conn),
    };
    let _permit = permit;
    serve_conn(conn, &cfg, &up, &agent, &attempt, read_budget).await;
}

/// Saturated queue: an explicit deny, written without ever parking the
/// accept loop and without spawning a task. The write goes through the std
/// stream on purpose: tokio's `UnixStream::try_write` answers `WouldBlock`
/// WITHOUT a syscall until the driver has polled the freshly accepted fd
/// once (`try_io` gates on the readiness bit), and this deny runs inside
/// the very `accept` that produced the socket, so the reply used to be
/// lost and the peer saw a bare close (caught by `lifecycle_tests::
/// a_full_queue_denies_instead_of_spawning_unbounded_tasks`). The fd is
/// forced non-blocking and the send buffer of a just-accepted socket is
/// empty, so `write_all` of the tiny reply returns at once; a peer that
/// is not reading (or any error) simply gets the connection closed, the
/// same deny.
fn deny_busy(conn: UnixStream) {
    let written = conn.into_std().and_then(|mut stream| {
        // Belt and braces: a non-blocking fd can only answer at once
        // (`write_all` propagates `WouldBlock` instead of spinning).
        stream.set_nonblocking(true)?;
        stream.write_all(BUSY_REPLY.as_bytes())
    });
    if let Err(e) = written {
        tracing::trace!(target: "init-pro", error = %e,
            "broker busy reply not written; closing the connection");
    }
    // Dropping the std stream closes the socket; no task is spawned.
}
