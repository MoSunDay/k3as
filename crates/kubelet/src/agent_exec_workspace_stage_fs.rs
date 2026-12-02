//! The ON-WORKER filesystem steps of the Agent workspace stage, split out
//! of `stage` for the file-size budget: the root mkdir, the idempotent
//! scaffold (with its symlink containment), the bounded mkdir retry, the
//! mounts-table read and the prepare-failure classification. Every function
//! here is BLOCKING `std::fs` that may sit behind a wedged NFS mount, so it
//! runs on the isolated worker `stage` dispatches -- never inline on a
//! runtime thread; a hang is the stage's budget, not a runtime thread.

use std::fs::Metadata;
use std::io;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::time::Duration;

use super::verdict::{is_transient_io, StageError};

const MOUNTS_FILE: &str = "/proc/self/mounts";
const RETRY_PAUSE: Duration = Duration::from_millis(500);
const PREPARE_ATTEMPTS: u32 = 3;
const SCAFFOLD_SUBDIRS: [&str; 3] = ["skills", "tools", "mem"];
const OPENCODER_DIR: &str = ".opencoder";

/// The mounts table the (re)mount decision reads: `/proc/self/mounts` --
/// procfs, never a network mount. Tests may substitute the table for ONE
/// root (`test_util::mounts_table_for`), so a FOREIGN-source mount can be
/// staged without a real mount.
#[cfg_attr(not(test), allow(unused_variables))] // the override is keyed by the root
pub(super) fn mounts_text(root: &Path) -> io::Result<String> {
    #[cfg(test)]
    if let Some(text) = super::test_util::mounts_table_for(root) {
        return Ok(text);
    }
    std::fs::read_to_string(MOUNTS_FILE)
}

/// `mkdir -p <parent>` then `mkdir <root>` -- never `create_dir_all(root)`:
/// after an anyhome restart the NFSv3 hard mount is STALE and a stat() on
/// it never completes (F10); mkdir(2) on the local parent answers EEXIST
/// at once, and liveness is decided by the probe below.
pub(super) fn ensure_root(root: &Path) -> io::Result<()> {
    if let Some(parent) = root.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::create_dir(root) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e),
    }
}

/// Idempotent scaffold mirroring the server-side keeper layout (Q37):
/// `skills/`, `tools/`, `mem/` and the `.opencoder/skills -> ../skills`
/// bridge that redirects opencoder's HOME-based skill lookup into the
/// shared export (A2). Returns whether `prompt.md` is a REGULAR file.
///
/// Symlink containment (workspace I/O hardening, P2): the workspace content
/// is tenant-controlled (the anyhome export), and the scaffold CREATES
/// below two of its entries, so those entries must be REAL directories --
/// decided by `lstat`, never by a path the kernel resolves: the host dir
/// itself, and `.opencoder` BEFORE `.opencoder/skills` is created under it.
/// A planted `.opencoder -> /outside` link used to make the bridge land
/// INSIDE the outside tree (and opencoder read skills from there); now the
/// stage fails `WorkspacePrepareFailed` and writes nothing anywhere -- the
/// link's target is never touched. `prompt.md` is classified by `lstat`
/// too: a symlink (even one to a regular file) is not a prompt file.
pub(super) fn scaffold(dir: &Path) -> io::Result<bool> {
    ensure_real_dir(dir)?;
    for sub in SCAFFOLD_SUBDIRS {
        create_dir_retrying(&dir.join(sub))?;
    }
    let opencoder = dir.join(OPENCODER_DIR);
    ensure_real_dir(&opencoder)?;
    let bridge = opencoder.join("skills");
    match symlink("../skills", &bridge) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    match std::fs::symlink_metadata(dir.join("prompt.md")) {
        Ok(md) if is_real_file(&md) => Ok(true),
        // Present but something else -- a symlink included: not a prompt.
        Ok(_) => Ok(false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        // Any other verdict (EIO/ESTALE through the mount) is reported,
        // never read as "no prompt file".
        Err(e) => Err(e),
    }
}

/// Require `dir` to be a REAL directory, creating it when absent, and
/// re-verify AFTER the create: `create_dir_all` follows a symlink planted
/// in between (or already there) and answers `Ok`, so the verdict after
/// creation is what counts. Anything else found at the path is a
/// deterministic failure for the caller (`WorkspacePrepareFailed`).
fn ensure_real_dir(dir: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(dir) {
        Ok(md) if is_real_dir(&md) => return Ok(()),
        Ok(md) => return Err(not_a_real_dir(dir, &md)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    create_dir_retrying(dir)?;
    match std::fs::symlink_metadata(dir) {
        Ok(md) if is_real_dir(&md) => Ok(()),
        Ok(md) => Err(not_a_real_dir(dir, &md)),
        Err(e) => Err(e),
    }
}

/// A real directory (`lstat` metadata: a symlink is never a dir here).
fn is_real_dir(md: &Metadata) -> bool {
    md.is_dir() && !md.file_type().is_symlink()
}

/// A regular file (`lstat` metadata: a symlink is never a file here).
fn is_real_file(md: &Metadata) -> bool {
    md.is_file() && !md.file_type().is_symlink()
}

fn not_a_real_dir(dir: &Path, md: &Metadata) -> io::Error {
    let what = if md.file_type().is_symlink() {
        "a symlink"
    } else {
        "not a directory"
    };
    io::Error::other(format!(
        "{} is {what} (refusing to scaffold through it)",
        dir.display()
    ))
}

/// `create_dir_all` with the bounded F6 retry: a just-established NFS
/// mount may answer EIO while anyhome's restarted plane settles; three
/// tries half a second apart close it. A DETERMINISTIC error returns at
/// once (the caller classifies it terminal); the last transient one is
/// returned for the caller's transient classification.
fn create_dir_retrying(dir: &Path) -> io::Result<()> {
    let mut last: Option<io::Error> = None;
    for attempt in 0..PREPARE_ATTEMPTS {
        match std::fs::create_dir_all(dir) {
            Ok(()) => return Ok(()),
            Err(e) if !is_transient_io(&e) => return Err(e),
            Err(e) => {
                last = Some(e);
                if attempt + 1 < PREPARE_ATTEMPTS {
                    std::thread::sleep(RETRY_PAUSE);
                }
            }
        }
    }
    Err(last.unwrap_or_else(|| io::Error::other("mkdir retry exhausted")))
}

/// The outcome of a failed prepare step: a transient I/O verdict (ESTALE/
/// EIO/timeout through the mount) is retryable Pending, anything else
/// (EACCES, EROFS, a planted symlink) the terminal `WorkspacePrepareFailed`.
pub(super) fn prepare_failed(key: &Path, dir: &Path, e: &io::Error) -> StageError {
    let what = format!("prepare {}: {e}", dir.display());
    if is_transient_io(e) {
        StageError::Transient {
            reason: "WorkspaceIOTransient",
            msg: format!("{what} (server settling?; retrying; key {})", key.display()),
        }
    } else {
        StageError::Fatal {
            reason: "WorkspacePrepareFailed",
            msg: what,
        }
    }
}
