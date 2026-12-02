//! T7.7 (Q63) secure `.init-pro` control plane inside the per-agent
//! workspace of the hardened Agent sandbox.
//!
//! The workspace is a designated writable surface for the sandbox uid, so
//! EVERY entry under it — including `.init-pro` — must be treated as
//! attacker-controlled between attempts. The node must therefore never
//! write through a path it has not verified: the historical
//! `fs::write(<ws>/.init-pro/policy.json)` follows a planted symlink and,
//! running as node root, overwrites an arbitrary host file (the bug this
//! module closes).
//!
//! Contract (fail-closed: any violation is an `Err`, so the attempt stays
//! Pending/Failed — never a silent legacy fallback):
//! * `.init-pro` is a NODE-OWNED real directory, mode `0755`. A planted
//!   symlink/file is removed (the link itself, never its target); a legacy
//!   world-writable dir is closed in place; a foreign-owned dir is refused.
//!   The sandbox uid can thus never create, rename or unlink an entry in it.
//! * `policy.json` is written by the node ONLY: the stale entry is removed
//!   and the new file is created with `create_new` (`O_CREAT|O_EXCL` —
//!   Linux refuses to follow a symlink, so a racing/replaced entry fails
//!   closed instead of redirecting the write). `0644`, node-owned.
//! * `audit.jsonl` and `reply.md` are NODE-OWNED `0666` regular files: the
//!   non-root runner (uid 1000) appends to / truncates them — the one write
//!   the control plane grants it — while the `0755` dir denies it any
//!   rename/unlink/create. `reply.md` is emptied before every attempt.
//! * Reads (`audit_denial_count`) open with `O_NOFOLLOW|O_NONBLOCK` and
//!   verify a regular file: a symlink/FIFO planted at the audit path can
//!   neither redirect the read nor hang the node. Only the last 256 KiB are
//!   read (the audit is append-only, so the current attempt sits at the end).

use std::fs::{Metadata, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use nix::unistd::Uid;

/// Name of the node-owned control dir inside the per-agent workspace.
pub(crate) const INIT_PRO_DIR: &str = ".init-pro";
const POLICY_FILE: &str = "policy.json";
const AUDIT_FILE: &str = "audit.jsonl";
const REPLY_FILE: &str = "reply.md";
/// Node-owned, NOT world-writable: the sandbox uid can never create,
/// rename or unlink an entry here (ownership is the guard; the workspace
/// root additionally carries the sticky bit, see `open_workspace_to_sandbox`).
const DIR_MODE: u32 = 0o755;
/// Node-owned bytes, world-readable (the sandbox uid must read the policy).
const POLICY_MODE: u32 = 0o644;
/// Node-owned, world-writable: the ONE write the control plane grants the
/// non-root runner (append the audit, truncate+write the reply).
const RUNNER_FILE_MODE: u32 = 0o666;
/// Never traverse a symlink, never block on a FIFO at the audit path.
const OPEN_NOFOLLOW_NONBLOCK: i32 = nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK;

/// `<ws>/.init-pro` (host side; the in-container path is the api
/// `SANDBOX_*_FILE` constants, `/workspace/.init-pro/...`).
pub(crate) fn control_dir(ws_host: &Path) -> PathBuf {
    ws_host.join(INIT_PRO_DIR)
}

fn node_uid() -> u32 {
    Uid::effective().as_raw()
}

fn dir_owner_is_vouched(dir: &Path, meta: &Metadata) -> bool {
    let uid = meta.uid();
    if uid == node_uid() {
        return true;
    }
    // Root-squashed NFS attributes node writes to its anonymous uid. Trust
    // that uid only when it also owns the workspace root, and never trust
    // the sandbox uid itself.
    uid != 1000
        && dir
            .parent()
            .and_then(|root| std::fs::symlink_metadata(root).ok())
            .is_some_and(|root| root.uid() == uid)
}

fn control_file_owner_is_vouched(path: &Path, meta: &Metadata) -> bool {
    path.parent()
        .and_then(|dir| std::fs::symlink_metadata(dir).ok())
        .is_some_and(|dir| dir.is_dir() && dir.uid() == meta.uid())
}

/// Chmod an already-open directory, never a pathname that can be swapped
/// for a symlink between lstat and chmod.
pub(crate) fn chmod_dir_no_follow(path: &Path, mode: u32) -> io::Result<()> {
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(OPEN_NOFOLLOW_NONBLOCK | nix::libc::O_DIRECTORY)
        .open(path)?;
    dir.set_permissions(std::fs::Permissions::from_mode(mode))
}

/// A real directory (`lstat`, so a symlink is never a dir here).
fn is_real_dir(meta: &Metadata) -> bool {
    meta.is_dir() && !meta.file_type().is_symlink()
}

/// A regular file (`lstat`, so a symlink is never a file here).
fn is_real_file(meta: &Metadata) -> bool {
    meta.is_file() && !meta.file_type().is_symlink()
}

fn mode_of(meta: &Metadata) -> u32 {
    meta.permissions().mode() & 0o7777
}

fn denied(what: &str, path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("T7.7 control plane: {what}: {}", path.display()),
    )
}

fn verify_control_dir(dir: &Path) -> io::Result<()> {
    let meta = std::fs::symlink_metadata(dir)?;
    if !is_real_dir(&meta) {
        return Err(denied("not a real directory", dir));
    }
    if !dir_owner_is_vouched(dir, &meta) {
        return Err(denied(
            "directory owner is not vouched by the node/workspace",
            dir,
        ));
    }
    if mode_of(&meta) != DIR_MODE {
        return Err(denied("directory mode is not 0755", dir));
    }
    Ok(())
}

/// Establish `.init-pro` as a node-owned real `0755` dir. A node-owned real
/// dir is reused and, when the legacy world-open walk left it writable,
/// closed in place (the node never recursively deletes the tree). A planted
/// symlink/file is removed by NAME — `remove_file` unlinks a symlink itself
/// and never touches its target — and the dir is recreated with
/// `create_dir` (which, like `O_EXCL`, fails instead of following a racing
/// symlink). A real dir owned by another uid is refused (fail closed: the
/// node cannot vouch for its contents, e.g. root-squashed NFS, Q36).
pub(crate) fn ensure_control_dir(ws_host: &Path) -> io::Result<PathBuf> {
    let dir = control_dir(ws_host);
    // `<ws>` itself is node-controlled (only the ENTRIES under it are
    // attacker-reachable, see `open_workspace_to_sandbox`), so materializing
    // a missing workspace here never walks a planted link in a writable dir.
    let create = || -> io::Result<()> {
        if let Some(parent) = dir.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::create_dir(&dir)?;
        chmod_dir_no_follow(&dir, DIR_MODE)
    };
    match std::fs::symlink_metadata(&dir) {
        Ok(meta) if is_real_dir(&meta) => {
            if !dir_owner_is_vouched(&dir, &meta) {
                return Err(denied(
                    "directory owner is not vouched by the node/workspace",
                    &dir,
                ));
            }
            if mode_of(&meta) != DIR_MODE {
                chmod_dir_no_follow(&dir, DIR_MODE)?;
            }
        }
        Ok(_) => {
            std::fs::remove_file(&dir)?;
            create()?;
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => create()?,
        Err(e) => return Err(e),
    }
    verify_control_dir(&dir)?;
    Ok(dir)
}

fn verify_runner_file(path: &Path) -> io::Result<()> {
    let meta = std::fs::symlink_metadata(path)?;
    if !is_real_file(&meta)
        || !control_file_owner_is_vouched(path, &meta)
        || mode_of(&meta) != RUNNER_FILE_MODE
    {
        return Err(denied("not a node-owned 0666 regular file", path));
    }
    Ok(())
}

fn create_runner_file(path: &Path) -> io::Result<()> {
    let f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(RUNNER_FILE_MODE)
        .custom_flags(OPEN_NOFOLLOW_NONBLOCK)
        .open(path)?;
    f.set_permissions(std::fs::Permissions::from_mode(RUNNER_FILE_MODE))?;
    f.sync_all()?;
    verify_runner_file(path)
}

/// Ensure a node-owned `0666` regular file the non-root runner may write.
/// A foreign entry (symlink, FIFO, non-node owner) is unlinked BY NAME and
/// recreated — never followed or truncated; a directory is refused (the
/// node never recursively deletes an unknown tree). `truncate` empties a
/// reused file in place.
fn ensure_runner_writable(path: &Path, truncate: bool) -> io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "control file has no parent"))?;
    verify_control_dir(dir)?;
    match std::fs::symlink_metadata(path) {
        Ok(meta) if is_real_file(&meta) && control_file_owner_is_vouched(path, &meta) => {
            let f = OpenOptions::new()
                .write(true)
                .custom_flags(OPEN_NOFOLLOW_NONBLOCK)
                .open(path)?;
            f.set_permissions(std::fs::Permissions::from_mode(RUNNER_FILE_MODE))?;
            if truncate {
                f.set_len(0)?;
            }
            f.sync_all()?;
        }
        Ok(meta) if is_real_dir(&meta) => {
            return Err(denied("control entry is a directory", path));
        }
        Ok(_) => {
            std::fs::remove_file(path)?; // unlinks a symlink itself
            create_runner_file(path)?;
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => create_runner_file(path)?,
        Err(e) => return Err(e),
    }
    verify_runner_file(path)
}

/// Write node-owned bytes to `path` with remove + `create_new` (`O_EXCL`):
/// a symlink (planted before the attempt or raced into the gap) makes the
/// create fail with `AlreadyExists` instead of redirecting the write.
fn write_node_file(path: &Path, body: &[u8], mode: u32) -> io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "control file has no parent"))?;
    verify_control_dir(dir)?;
    match std::fs::symlink_metadata(path) {
        Ok(meta) if is_real_dir(&meta) => {
            return Err(denied("control entry is a directory", path));
        }
        Ok(_) => std::fs::remove_file(path)?, // unlinks a symlink itself
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .custom_flags(OPEN_NOFOLLOW_NONBLOCK)
        .open(path)?;
    f.set_permissions(std::fs::Permissions::from_mode(mode))?;
    f.write_all(body)?;
    f.sync_all()?;
    // Post-write: the path must still be OUR regular file with our bytes
    // (the 0755 dir keeps the sandbox from swapping it; verify anyway).
    let meta = std::fs::symlink_metadata(path)?;
    if !is_real_file(&meta)
        || !control_file_owner_is_vouched(path, &meta)
        || mode_of(&meta) != mode
        || meta.len() != body.len() as u64
    {
        return Err(denied(
            "write did not land as a node-owned regular file",
            path,
        ));
    }
    Ok(())
}

/// Full pre-attempt contract: fresh policy + the two runner-writable
/// files. Returns the host path of `policy.json`.
pub(crate) fn prepare(ws_host: &Path, policy_body: &[u8]) -> io::Result<PathBuf> {
    let dir = ensure_control_dir(ws_host)?;
    let policy = dir.join(POLICY_FILE);
    write_node_file(&policy, policy_body, POLICY_MODE)?;
    ensure_runner_writable(&dir.join(AUDIT_FILE), false)?;
    ensure_runner_writable(&dir.join(REPLY_FILE), true)?;
    verify(ws_host)?;
    Ok(policy)
}

/// Re-verify the whole control plane right before the sandbox starts
/// (after the workspace chmod walk, which must never touch `.init-pro`).
pub(crate) fn verify(ws_host: &Path) -> io::Result<()> {
    let dir = control_dir(ws_host);
    verify_control_dir(&dir)?;
    let policy = dir.join(POLICY_FILE);
    let meta = std::fs::symlink_metadata(&policy)?;
    if !is_real_file(&meta)
        || !control_file_owner_is_vouched(&policy, &meta)
        || mode_of(&meta) != POLICY_MODE
        || meta.len() == 0
    {
        return Err(denied(
            "policy.json is not a node-owned non-empty 0644 regular file",
            &policy,
        ));
    }
    verify_runner_file(&dir.join(AUDIT_FILE))?;
    verify_runner_file(&dir.join(REPLY_FILE))?;
    Ok(())
}

/// Bounded, no-follow read of a control file: at most the LAST `max_bytes`
/// (+1 lookahead byte to recognise a line boundary; the audit is
/// append-only, so the current attempt's lines sit at the end, and a
/// partial first line of a cut body is dropped). `None` = absent, a
/// symlink, a FIFO/dir, or unreadable (the audit count is advisory, Q63).
/// Lossy UTF-8 decoding: a sandbox-grown file can neither balloon the
/// node's memory nor break the read mid-codepoint.
pub(crate) fn read_control_file(path: &Path, max_bytes: u64) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !is_real_file(&meta) {
        return None;
    }
    let mut f = OpenOptions::new()
        .read(true)
        .custom_flags(OPEN_NOFOLLOW_NONBLOCK)
        .open(path)
        .ok()?;
    let fmeta = f.metadata().ok()?;
    if !fmeta.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    if fmeta.len() > max_bytes {
        // One extra byte tells whether the tail starts on a line boundary.
        f.seek(SeekFrom::End(-((max_bytes + 1) as i64))).ok()?;
        f.take(max_bytes + 1).read_to_end(&mut bytes).ok()?;
        let partial = if bytes.first() == Some(&b'\n') {
            1
        } else {
            bytes
                .iter()
                .position(|&b| b == b'\n')
                .map_or(0, |nl| nl + 1)
        };
        bytes.drain(..partial);
    } else {
        f.take(max_bytes).read_to_end(&mut bytes).ok()?;
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Long-run review (Q63): every function above is SYNCHRONOUS `std::fs`
/// on a path that may live behind a wedged NFS mount, so the async attempt
/// never calls them inline -- it dispatches them through the bounded,
/// isolated executor + quarantine of [`isolated`] (`run_isolated`, `refusal_for`).
#[path = "agent_sandbox_workspace_io.rs"]
pub(crate) mod isolated;

#[cfg(test)] // Q63 control-plane cases (file size limit)
#[path = "agent_sandbox_workspace_tests.rs"]
mod workspace_tests;
