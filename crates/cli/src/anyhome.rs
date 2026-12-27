//! Embedded anyhome wiring (TODO **T-anyhome**, decisions **Q36** and
//! **Q66**): the NFSv3 workspace plane behind Workflow/Agent/Pod
//! workspaces, served in-process by `init-pro server` on ONE port (NFS +
//! MOUNT + portmap multiplexed by `MoSunDay/nfsserve`).
//!
//! Backed directly by [`nfsserve::mirror_fs::MirrorFS`] (kernel `dirfd` +
//! `openat(O_NOFOLLOW)` zero-TOCTOU path isolation, SipHash-2-4 FH MAC,
//! sharded LRU FD cache, and 39x throughput optimizations) over
//! `<data-dir>/anyhome/fs` exported at `/`, so clients mount `host:/` (or
//! subpaths) and walk `/workflow/<id>`, `/agent/<id>`, and `/pod/<ns>/<name>`
//! (the paths pinned by `common::workspace`).
//!
//! Shutdown: `nfsserve` exposes no cancel seam, so the serve loop runs a
//! `tokio::select!` between `listener.handle_forever()` and the shared
//! [`infra::Shutdown`] token; dropping the listener future closes the
//! listening socket.
#![forbid(unsafe_code)]

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::Context;
use nfsserve::mirror_fs::MirrorFS;
use nfsserve::tcp::{NFSTcp, NFSTcpListener};
use storage::StorageBackend;
use tokio::task::JoinHandle;

/// The anyhome export subtrees pinned by `common::workspace` (Q36; Q43).
const WORKFLOW_ROOT: &str = "workflow";
const AGENT_ROOT: &str = "agent";
const POD_ROOT: &str = "pod";

/// `<data-dir>/anyhome/fs`: the directory `MirrorFS` exposes as `/`.
pub fn fs_root(data_dir: &Path) -> PathBuf {
    data_dir.join("anyhome/fs")
}

/// `--disable-anyhome`/`--anyhome-addr` -> the wired endpoint (T-anyhome, Q36).
pub fn anyhome_endpoint(disabled: bool, addr: &str) -> Option<String> {
    if disabled {
        None
    } else {
        Some(addr.to_string())
    }
}

/// Create the anyhome fs root plus `workflow/`, `agent/`, and `pod/` export
/// subtrees idempotently.
pub fn prepare_fs_roots(root: &Path) -> io::Result<()> {
    std::fs::create_dir_all(root)?;
    std::fs::create_dir_all(root.join(WORKFLOW_ROOT))?;
    std::fs::create_dir_all(root.join(AGENT_ROOT))?;
    std::fs::create_dir_all(root.join(POD_ROOT))?;
    Ok(())
}

/// Port component of a `host:port` anyhome address (used in the startup hint).
fn port_of(addr: &str) -> &str {
    addr.rsplit_once(':').map(|(_, port)| port).unwrap_or(addr)
}

/// Assemble and serve the embedded anyhome NFSv3 plane until [`infra::Shutdown`].
pub async fn serve_anyhome(
    data_dir: &Path,
    addr: &str,
    shutdown: infra::Shutdown,
) -> anyhow::Result<()> {
    let root = fs_root(data_dir);
    prepare_fs_roots(&root).with_context(|| format!("anyhome fs root {}", root.display()))?;
    let mirror = MirrorFS::try_new(root.clone())
        .with_context(|| format!("anyhome MirrorFS {}", root.display()))?;
    let mut listener = NFSTcpListener::bind(addr, mirror)
        .await
        .with_context(|| format!("anyhome bind {addr}"))?;
    listener.with_export_name("/");
    tracing::info!(
        target: "init-pro",
        addr = %addr,
        export = "/",
        fs_root = %root.display(),
        "NFSv3 (MirrorFS) listening. mount: mount.nfs -o vers=3,tcp,nolock,noacl,port={p},mountport={p} localhost:/ /mnt/anyhome",
        p = port_of(addr),
    );
    tokio::select! {
        res = listener.handle_forever() => res.context("anyhome nfsserve serve loop"),
        () = shutdown.cancelled() => Ok(()),
    }
}

/// Spawn the embedded anyhome NFS server plus its workspace keeper against
/// the server storage backend.
pub fn spawn_anyhome(
    data_dir: &Path,
    addr: &str,
    store: Arc<dyn StorageBackend>,
    shutdown: infra::Shutdown,
) -> io::Result<JoinHandle<()>> {
    let root = fs_root(data_dir);
    prepare_fs_roots(&root)?;
    let data_dir = data_dir.to_path_buf();
    let addr = addr.to_string();
    let alive = Arc::new(AtomicBool::new(true));
    let alive_for_daemon = alive.clone();
    let daemon = tokio::spawn(async move {
        if let Err(e) = serve_anyhome(&data_dir, &addr, shutdown).await {
            tracing::warn!(
                target: "init-pro",
                addr = %addr,
                error = %e,
                "anyhome failed (workspace plane degraded)"
            );
        }
        alive_for_daemon.store(false, Ordering::Relaxed);
    });
    crate::anyhome_keeper::spawn_workspace_keeper(store, root, alive);
    Ok(daemon)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "init-pro-anyhome-{tag}-{}-{:x}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn paths_follow_anyhome_layout() {
        assert_eq!(fs_root(Path::new("/dd")), PathBuf::from("/dd/anyhome/fs"));
    }

    #[test]
    fn endpoint_flag_wiring() {
        assert_eq!(
            anyhome_endpoint(false, "127.0.0.1:11111"),
            Some("127.0.0.1:11111".to_string())
        );
        assert_eq!(anyhome_endpoint(true, "127.0.0.1:11111"), None);
        assert_eq!(
            anyhome_endpoint(false, "0.0.0.0:0"),
            Some("0.0.0.0:0".to_string())
        );
    }

    #[test]
    fn prepare_fs_roots_creates_workflow_agent_and_pod_trees() {
        let root = tmp_dir("roots");
        prepare_fs_roots(&root).unwrap();
        assert!(root.join("workflow").is_dir());
        assert!(root.join("agent").is_dir());
        assert!(root.join("pod").is_dir());
        // Idempotent second call succeeds.
        prepare_fs_roots(&root).unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }
}
