//! Shared helpers of the workspace-stage test modules (`plan_tests`,
//! `stage_tests`, `quarantine_tests`): a claimed scratch dir, a FAKE
//! `mount.nfs` that records its argv, a valid plan, the outcome reader and
//! the per-root mounts-table override of the stage. Test-only; nothing
//! here runs in production builds.

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde_json::Value;

use super::*;

/// Short: the shape of the bound is under test, not its size.
pub(super) const WAIT: Duration = Duration::from_millis(400);
pub(super) const SETTLE: Duration = Duration::from_secs(5);

static SEQ: AtomicU64 = AtomicU64::new(0);

/// A fresh claimed scratch dir (pid + tag + seq; `create_dir` is the
/// exclusive test-and-set, the `nfs_mount.rs` precedent).
pub(super) fn temp_dir(tag: &str) -> PathBuf {
    loop {
        let dir = std::env::temp_dir().join(format!(
            "ip-ws-stage-{}-{tag}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        match std::fs::create_dir(&dir) {
            Ok(()) => return dir,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => panic!("create temp dir {}: {e}", dir.display()),
        }
    }
}

/// A fake `mount.nfs`: records its argv next to itself (`<bin>.args`),
/// then runs `body`.
pub(super) fn fake_mount(tag: &str, body: &str) -> PathBuf {
    let dir = temp_dir(tag);
    let bin = dir.join("mount.nfs");
    let recorder = dir.join("mount.args");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{}'\n{body}\n",
        recorder.display()
    );
    std::fs::write(&bin, script).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

/// Every argv the fake helper recorded, one line per invocation.
pub(super) fn recorded(bin: &Path) -> Vec<String> {
    let mut path = bin.to_path_buf();
    path.set_extension("args");
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

/// A valid plan (the cases below are about the stage, not the parse).
pub(super) fn valid_plan(data: &Path, addr: Option<&str>, path: &str, name: &str) -> WorkspacePlan {
    plan_workspace(data, addr, path, name).expect("a valid workspace plan")
}

/// `(phase, reason)` of a failed stage: a failed stage is always an
/// observable `Ready=False` outcome.
pub(super) fn phase_of(out: Option<(&'static str, Value)>) -> (&'static str, String) {
    let (phase, cond) = out.expect("a failed stage is always an observable outcome");
    assert_eq!(cond["type"], objs::COND_READY);
    assert_eq!(cond["status"], "False");
    (
        phase,
        cond["reason"].as_str().unwrap_or_default().to_string(),
    )
}

/// The mounts-table override of the stage (`stage_fs::mounts_text`), keyed
/// by ROOT: a test stages the mount table of exactly its own root -- a
/// foreign-source mount without a real mount -- and the parallel cases
/// (each with its own root) still read the real `/proc/self/mounts`.
type MountsTables = HashMap<PathBuf, String>;
static MOUNTS_TABLES: OnceLock<Mutex<MountsTables>> = OnceLock::new();

/// Make the stage see `text` as `/proc/self/mounts` for `root` (the
/// `<source> <mountpoint> <fstype> <opts> 0 0` line shape).
pub(super) fn set_mounts_table(root: &Path, text: &str) {
    MOUNTS_TABLES
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(root.to_path_buf(), text.to_string());
}

/// The override registered for `root`, if any (`stage_fs::mounts_text`).
pub(crate) fn mounts_table_for(root: &Path) -> Option<String> {
    MOUNTS_TABLES
        .get()?
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(root)
        .cloned()
}
